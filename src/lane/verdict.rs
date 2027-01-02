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
///
/// The verdict is then checked against the lane's `FLOW:` lines (#703, #707,
/// see [`flows`]): a flow that passed every attempt is `PASS`, a flow with
/// failures and a later pass (rerun or some repeat loops) is `FLAKY`, and a
/// flow that never passed — or passed its first run and then failed every
/// repeat loop — is `FAIL`. When the written word claims more than that,
/// atr's verdict replaces it and the line says so ([`enforce`]).
/// [`parse_written`] is the word as the agent wrote it.
pub fn parse(text: &str) -> Option<(Verdict, String)> {
    let (written, line) = parse_written(text)?;
    let flows = flows(text);
    match enforce(written, &flows) {
        Some(v) => Some((v, override_line(v, written, &flows))),
        None => Some((written, line)),
    }
}

/// The last verdict line of `text` as the agent wrote it, before atr checks
/// it against the `FLOW:` lines ([`parse`]).
pub fn parse_written(text: &str) -> Option<(Verdict, String)> {
    text.lines().rev().find_map(parse_line)
}

/// What one flow's recorded attempts add up to (#703, #707).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FlowStatus {
    /// Passed every attempt (first-try pass, plus all repeat loops when looped).
    Pass,
    /// Had failures and passed a later attempt (a clean rerun or some repeat
    /// loops): the later pass does not make it a pass.
    Flaky,
    /// Never passed, or passed its first run and then failed every repeat loop.
    Fail,
}

impl FlowStatus {
    /// `attempts`, in order, `true` for a pass. `None` when there are none.
    ///
    /// First-try pass with all repeat attempts passing is `Pass`. Failures
    /// with at least one later pass (rerun or some loops) is `Flaky`. No pass
    /// after the first attempt — either never passed, or passed its first run
    /// and failed every repeat loop (#707) — is `Fail`.
    pub fn of(attempts: &[bool]) -> Option<Self> {
        if attempts.is_empty() {
            return None;
        }
        if attempts.iter().all(|&p| p) {
            return Some(FlowStatus::Pass);
        }
        if attempts[1..].iter().any(|&p| p) {
            Some(FlowStatus::Flaky)
        } else {
            Some(FlowStatus::Fail)
        }
    }
}

/// One flow of a proof lane and its attempts, as its `FLOW:` line says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flow {
    pub name: String,
    /// In order, `true` for a pass.
    pub attempts: Vec<bool>,
    /// Attempts explicitly marked as repeat loops (`loop` / `loopN` / `loops`)
    /// on the line, if any (#707). Empty when the line did not mark phases.
    pub loops: Vec<bool>,
}

impl Flow {
    pub fn status(&self) -> FlowStatus {
        if self.attempts.is_empty() {
            return FlowStatus::Fail;
        }
        if self.attempts.iter().all(|&p| p) {
            return FlowStatus::Pass;
        }
        // When the line explicitly marked repeat loops (`loop1`, `loop 2`,
        // `loops`), all-failing loops make the flow FAIL even when an earlier
        // run (`full` or its `rerun`) passed, and a passing loop makes a mixed
        // flow FLAKY (#707).
        if !self.loops.is_empty() {
            return if self.loops.iter().any(|&p| p) {
                FlowStatus::Flaky
            } else {
                FlowStatus::Fail
            };
        }
        FlowStatus::of(&self.attempts).unwrap_or(FlowStatus::Fail)
    }
}

/// The flows a proof lane reported, one `FLOW: <name> <attempts>` line each
/// (#703), in the order first seen: `FLOW: customer.smoke FAIL PASS` is a
/// flow that failed the suite and passed its clean rerun. An attempt is
/// `PASS`/`PASSED` or `FAIL`/`FAILED`, any case, separated by spaces,
/// commas, slashes or arrows (`FAIL -> PASS`); connectives and phase labels
/// between them are skipped (`FAIL then PASS`, `full FAIL loop1 PASS`), and the first other word ends the list. Markdown
/// around the line is ignored, as for `VERDICT:`. A line with no attempt is
/// not a flow. The same flow on several lines (names in any case): the last
/// line wins.
pub fn flows(text: &str) -> Vec<Flow> {
    let mut out: Vec<Flow> = Vec::new();
    for flow in text.lines().filter_map(parse_flow_line) {
        match out
            .iter_mut()
            .find(|f| f.name.eq_ignore_ascii_case(&flow.name))
        {
            Some(f) => *f = flow,
            None => out.push(flow),
        }
    }
    out
}

/// The lane verdict `flows` add up to: any `FAIL` flow is `FAIL`, else any
/// `FLAKY` flow is `FLAKY`, else `PASS`. `None` without flows.
pub fn flows_verdict(flows: &[Flow]) -> Option<Verdict> {
    let worst = flows.iter().map(Flow::status).max()?;
    Some(match worst {
        FlowStatus::Pass => Verdict::Pass,
        FlowStatus::Flaky => Verdict::Flaky,
        FlowStatus::Fail => Verdict::Fail,
    })
}

/// The verdict atr puts in place of the agent's `written` one, or `None`
/// when it stands (#703, #707). atr only ever makes a verdict stricter: a
/// written `PASS` over a flaky flow is `FLAKY`, a written `PASS` or `FLAKY`
/// over a failing flow (never passed, or passed its first run and failed every
/// repeat loop) is `FAIL`. A written `FAIL` stays, even when every flow passed
/// (the agent may have seen the change not work), and so does `NOT PROVEN`
/// (the flows could not show the change).
pub fn enforce(written: Verdict, flows: &[Flow]) -> Option<Verdict> {
    fn rank(v: Verdict) -> Option<u8> {
        match v {
            Verdict::Pass => Some(0),
            Verdict::Flaky => Some(1),
            Verdict::Fail => Some(2),
            Verdict::NotProven => None,
        }
    }
    let derived = flows_verdict(flows)?;
    (rank(derived)? > rank(written)?).then_some(derived)
}

/// The verdict line of an overridden verdict: the enforced word first (so
/// every reader takes it), then which flows made it and what the agent
/// wrote, in lower case so no reader takes that word for the verdict.
fn override_line(v: Verdict, written: Verdict, flows: &[Flow]) -> String {
    let failed_loops_only = |f: &Flow| {
        f.status() == FlowStatus::Fail
            && (f.attempts.iter().any(|&p| p)
                || (!f.loops.is_empty() && f.loops.len() == f.attempts.len()))
    };
    let join = |pred: &dyn Fn(&Flow) -> bool| -> String {
        flows
            .iter()
            .filter(|f| pred(f))
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut why = Vec::new();
    for (label, list) in [
        (
            "failed every attempt",
            join(&|f| f.status() == FlowStatus::Fail && !failed_loops_only(f)),
        ),
        ("failed every repeat loop", join(&failed_loops_only)),
        (
            "failed and passed",
            join(&|f| f.status() == FlowStatus::Flaky),
        ),
    ] {
        if !list.is_empty() {
            why.push(format!("{list} {label}"));
        }
    }
    let line = format!(
        "VERDICT: {} - atr override, the agent wrote {}: {}",
        v.as_str(),
        written.as_str().to_ascii_lowercase(),
        why.join("; ")
    );
    line.chars()
        .take(MAX_LINE)
        .collect::<String>()
        .trim()
        .to_string()
}

/// One `FLOW:` line, or `None`.
fn parse_flow_line(raw: &str) -> Option<Flow> {
    const LEAD: &[char] = &['#', '>', '-', '*', '+', '_', '`', '|', ' ', '\t'];
    const MARK: &[char] = &['*', '_', '`', ' ', '\t'];
    let line = raw.trim().trim_start_matches(LEAD);
    let head = line.get(..4)?;
    if !head.eq_ignore_ascii_case("flow") {
        return None;
    }
    let rest = line[4..].trim_start_matches(MARK);
    let rest = rest.strip_prefix(':').or_else(|| rest.strip_prefix('='))?;
    // Not `_`: it may start a flow id (`_smoke` is not `smoke`).
    let mut words = rest
        .trim_start_matches(['*', '`', ' ', '\t'])
        .split_whitespace();
    let name: String = words
        .next()?
        .chars()
        .filter(|c| !matches!(c, '*' | '`' | '|'))
        .collect();
    // Only punctuation after the name; `_` may be part of a flow id.
    let name = name.trim_end_matches([',', ':', ';']);
    if name.is_empty() {
        return None;
    }
    let mut attempts = Vec::new();
    let mut loops = Vec::new();
    let mut in_loops = false;
    let tail = words.collect::<Vec<_>>().join(" ");
    for w in tail
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        match attempt(w) {
            Some(pass) => {
                attempts.push(pass);
                if in_loops {
                    loops.push(pass);
                }
            }
            None if is_filler(w) => {
                if is_loop_label(w) {
                    in_loops = true;
                } else if exits_loop_label(w) {
                    in_loops = false;
                }
            }
            None => break,
        }
    }
    (!attempts.is_empty()).then(|| Flow {
        name: name.to_string(),
        attempts,
        loops,
    })
}

/// Whether `word` marks repeat-loop attempts (`loop`, `loops`, `loop1`, …).
fn is_loop_label(word: &str) -> bool {
    let w = word.to_ascii_lowercase();
    matches!(w.as_str(), "loop" | "loops")
        || w.strip_prefix("loop")
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// Whether `word` switches out of repeat-loop mode (`full`, `rerun`, `re` from
/// `re-run`, `retry`), so a rerun/retry after loops is not counted as a loop.
fn exits_loop_label(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "full" | "re" | "rerun" | "retry"
    )
}

/// A word between attempts that is skipped: a connective or a phase label
/// (`then`, `and`, `on`, `full`, `rerun`, `re-run`, `retry`, `loop2`,
/// `loop 2`, `loops`, `attempt3`, `run1`).
fn is_filler(word: &str) -> bool {
    let w = word.to_ascii_lowercase();
    let words = [
        "then", "and", "on", "full", "re", "rerun", "retry", "loop", "loops", "attempt", "run",
    ];
    if words.contains(&w.as_str()) || w.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    ["loop", "attempt", "run"].iter().any(|p| {
        w.strip_prefix(p)
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
    })
}

/// `Some(true)` for a pass, `Some(false)` for a fail.
fn attempt(word: &str) -> Option<bool> {
    ["pass", "passed"]
        .iter()
        .any(|w| word.eq_ignore_ascii_case(w))
        .then_some(true)
        .or_else(|| {
            ["fail", "failed"]
                .iter()
                .any(|w| word.eq_ignore_ascii_case(w))
                .then_some(false)
        })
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
    fn a_flow_that_passes_only_on_its_rerun_makes_the_lane_flaky() {
        // #703: the agent wrote PASS, atr says FLAKY.
        let text = "FLOW: customer.smoke PASS\nFLOW: provider.smoke FAIL PASS\nVERDICT: PASS 2/2";
        let (v, line) = parse(text).unwrap();
        assert_eq!(v, Verdict::Flaky);
        assert_eq!(
            line,
            "VERDICT: FLAKY - atr override, the agent wrote pass: provider.smoke failed and passed"
        );
        assert_eq!(parse_written(text).unwrap().0, Verdict::Pass);
        // Every reader follows: the run outcome, and the hub's lane result.
        assert_eq!(lane_outcome("success", text), "proof_flaky");
        assert_eq!(lane_outcome("checked", text), "proof_flaky");
        assert_eq!(
            crate::lane_result::parse_proof(text),
            Some(("FLAKY".to_string(), None, None))
        );
        // A FLAKY written verdict stands as written.
        let text = "FLOW: provider.smoke FAIL -> PASS\nVERDICT: FLAKY provider.smoke";
        assert_eq!(
            parse(text),
            Some((Verdict::Flaky, "VERDICT: FLAKY provider.smoke".into()))
        );
    }

    #[test]
    fn flows_that_all_pass_keep_the_written_verdict() {
        let text = "FLOW: a PASS\nFLOW: b passed\nVERDICT: PASS 2/2";
        assert_eq!(
            parse(text),
            Some((Verdict::Pass, "VERDICT: PASS 2/2".into()))
        );
        assert_eq!(lane_outcome("success", text), "success");
        // atr never makes a verdict less strict.
        let text = "FLOW: a PASS\nVERDICT: FAIL the screen is still wrong";
        assert_eq!(parse(text).unwrap().0, Verdict::Fail);
        let text = "FLOW: a PASS\nVERDICT: FLAKY";
        assert_eq!(parse(text).unwrap().0, Verdict::Flaky);
    }

    #[test]
    fn a_flow_that_fails_every_attempt_makes_the_lane_fail() {
        let text = "FLOW: a PASS\nFLOW: b FAIL FAIL\nVERDICT: PASS";
        let (v, line) = parse(text).unwrap();
        assert_eq!(v, Verdict::Fail);
        assert_eq!(
            line,
            "VERDICT: FAIL - atr override, the agent wrote pass: b failed every attempt"
        );
        assert_eq!(lane_outcome("success", text), "proof_failed");
        let text = "FLOW: b FAIL, FAIL\nVERDICT: FLAKY";
        assert_eq!(parse(text).unwrap().0, Verdict::Fail);
    }

    #[test]
    fn the_lane_result_keeps_the_enforced_word() {
        // A flow name with a loop count or a verdict word in it does not
        // change what the lane result records.
        for (text, want) in [
            ("FLOW: smoke.1/1 FAIL FAIL\nVERDICT: PASS 2/2", "FAIL"),
            ("FLOW: FLAKY.check FAIL FAIL\nVERDICT: PASS", "FAIL"),
            ("FLOW: FAIL.check FAIL PASS\nVERDICT: PASS 3/3", "FLAKY"),
        ] {
            assert_eq!(parse(text).unwrap().0.as_str(), want, "{text}");
            assert_eq!(
                crate::lane_result::parse_proof(text),
                Some((want.to_string(), None, None)),
                "{text}"
            );
        }
        // A loop count on the agent's line cannot make it less strict
        // than its flows.
        for (text, want) in [
            ("FLOW: a FAIL PASS\nVERDICT: FLAKY 5/5", "FLAKY"),
            ("FLOW: a FAIL FAIL\nVERDICT: FAIL 3/3", "FAIL"),
            ("FLOW: a FAIL FAIL\nVERDICT: FAIL 1/3", "FAIL"),
        ] {
            assert_eq!(
                crate::lane_result::parse_proof(text),
                Some((want.to_string(), None, None)),
                "{text}"
            );
        }
        // An override keeps a stricter count on the agent's line.
        assert_eq!(
            crate::lane_result::parse_proof("FLOW: a FAIL PASS\nVERDICT: PASS 0/3"),
            Some(("FAIL".to_string(), Some(0), Some(3)))
        );
        // A written FAIL over passing flows is not loosened by `3/3`.
        assert_eq!(
            crate::lane_result::parse_proof("FLOW: a PASS\nVERDICT: FAIL 3/3"),
            Some(("FAIL".to_string(), None, None))
        );
        // A stricter count still decides.
        assert_eq!(
            crate::lane_result::parse_proof("FLOW: a PASS\nVERDICT: PASS 2/3"),
            Some(("FLAKY".to_string(), Some(2), Some(3)))
        );
        // A verdict that stands keeps its loop count.
        assert_eq!(
            crate::lane_result::parse_proof("FLOW: a PASS\nVERDICT: PASS 5/5"),
            Some(("PASS".to_string(), Some(5), Some(5)))
        );
    }

    #[test]
    fn a_mixed_lane_takes_its_worst_flow() {
        let text = "\
| FLOW: a PASS |
- FLOW: `b` FAIL then PASS
**FLOW:** c FAIL rerun FAIL
FLOW: d pass
VERDICT: PASS";
        let fl = flows(text);
        let got: Vec<_> = fl.iter().map(|f| (f.name.as_str(), f.status())).collect();
        assert_eq!(
            got,
            [
                ("a", FlowStatus::Pass),
                ("b", FlowStatus::Flaky),
                ("c", FlowStatus::Fail),
                ("d", FlowStatus::Pass),
            ]
        );
        let (v, line) = parse(text).unwrap();
        assert_eq!(v, Verdict::Fail);
        assert_eq!(
            line,
            "VERDICT: FAIL - atr override, the agent wrote pass: c failed every attempt; b failed and passed"
        );
        // Without the failed flow the lane is FLAKY.
        let text = "FLOW: a PASS\nFLOW: b FAIL PASS\nFLOW: d PASS\nVERDICT: PASS";
        assert_eq!(parse(text).unwrap().0, Verdict::Flaky);
    }

    #[test]
    fn not_proven_and_no_verdict_stay_as_they_are() {
        let text = "FLOW: a FAIL\nVERDICT: NOT PROVEN - device lost";
        assert_eq!(parse(text).unwrap().0, Verdict::NotProven);
        // Flow lines alone are not a verdict.
        assert_eq!(parse("FLOW: a PASS"), None);
        assert_eq!(lane_outcome("success", "FLOW: a PASS"), "not_proven");
    }

    #[test]
    fn flow_lines_read_their_attempts() {
        let one = |l: &str| flows(l).into_iter().next();
        assert_eq!(
            one("FLOW: customer.smoke FAIL PASS"),
            Some(Flow {
                name: "customer.smoke".into(),
                attempts: vec![false, true],
                loops: vec![],
            })
        );
        assert_eq!(
            one("flow = x failed/passed").unwrap().attempts,
            [false, true]
        );
        assert_eq!(
            one("FLOW: x PASS (first try, no FAIL)").unwrap().attempts,
            [true]
        );
        assert_eq!(one("FLOW: x FAIL → PASS").unwrap().attempts, [false, true]);
        // Not flows: prose, no attempt, no name, another word.
        assert_eq!(one("Flow: the login screen failed"), None);
        assert_eq!(one("FLOW: x"), None);
        assert_eq!(one("FLOW: PASS"), None);
        // Phase labels between attempts are skipped.
        assert_eq!(
            one("FLOW: x full FAIL loop1 PASS loop2 PASS")
                .unwrap()
                .attempts,
            [false, true, true]
        );
        assert_eq!(one("FLOW: x FAIL looping PASS").unwrap().attempts, [false]);
        assert_eq!(
            one("FLOW: x PASS on re-run FAIL").unwrap().attempts,
            [true, false]
        );
        assert_eq!(
            one("FLOW: x FAIL loop 1 PASS").unwrap().attempts,
            [false, true]
        );
        // `_` is part of a flow id: `_smoke` and `smoke_` are not `smoke`.
        let text = "FLOW: _smoke FAIL\nFLOW: smoke PASS\nVERDICT: PASS";
        assert_eq!(flows(text).len(), 2);
        assert_eq!(parse(text).unwrap().0, Verdict::Fail);
        let fl = flows("FLOW: smoke FAIL\nFLOW: smoke_ PASS\nVERDICT: PASS");
        assert_eq!(fl.len(), 2);
        assert_eq!(
            parse("FLOW: smoke FAIL\nFLOW: smoke_ PASS\nVERDICT: PASS")
                .unwrap()
                .0,
            Verdict::Fail
        );
        assert_eq!(one("FLOW: smoke_, FAIL").unwrap().name, "smoke_");
        // A flow may be named like an attempt.
        assert_eq!(
            one("FLOW: fail FAIL FAIL").unwrap().attempts,
            [false, false]
        );
        assert_eq!(one("FLOWS: x PASS"), None);
        assert_eq!(one("The flow x PASS"), None);
        // The last line for a flow wins.
        let fl = flows("FLOW: x FAIL\nFLOW: X FAIL PASS");
        assert_eq!(fl.len(), 1);
        assert_eq!(fl[0].status(), FlowStatus::Flaky);
    }

    #[test]
    fn flow_status_by_attempts() {
        assert_eq!(FlowStatus::of(&[true]), Some(FlowStatus::Pass));
        assert_eq!(FlowStatus::of(&[true, true, true]), Some(FlowStatus::Pass));
        assert_eq!(FlowStatus::of(&[false, true]), Some(FlowStatus::Flaky));
        assert_eq!(
            FlowStatus::of(&[true, true, false]),
            Some(FlowStatus::Flaky)
        );
        assert_eq!(
            FlowStatus::of(&[true, false, true]),
            Some(FlowStatus::Flaky)
        );
        // #707: first run passes, then 0 of N repeat loops pass -> FAIL.
        assert_eq!(FlowStatus::of(&[true, false]), Some(FlowStatus::Fail));
        assert_eq!(
            FlowStatus::of(&[true, false, false, false]),
            Some(FlowStatus::Fail)
        );
        assert_eq!(
            FlowStatus::of(&[true, false, false, false, false, false]),
            Some(FlowStatus::Fail)
        );
        assert_eq!(FlowStatus::of(&[false]), Some(FlowStatus::Fail));
        assert_eq!(FlowStatus::of(&[false, false]), Some(FlowStatus::Fail));
        assert_eq!(FlowStatus::of(&[]), None);
    }

    #[test]
    fn first_run_pass_then_all_repeat_loops_fail_is_fail() {
        // #707: first run passed, then 0 of 3 repeat loops passed -> FAIL,
        // even when the agent wrote FLAKY or PASS.
        for (written_line, written_word) in [
            ("VERDICT: FLAKY 0/3", "flaky"),
            ("VERDICT: FLAKY", "flaky"),
            ("VERDICT: PASS", "pass"),
        ] {
            let text = format!(
                "FLOW: customer.smoke PASS\nFLOW: checkout PASS FAIL FAIL FAIL\n{written_line}"
            );
            let (v, line) = parse(&text).unwrap();
            assert_eq!(v, Verdict::Fail, "{text}");
            assert_eq!(
                line,
                format!(
                    "VERDICT: FAIL - atr override, the agent wrote {written_word}: checkout failed every repeat loop"
                ),
                "{text}"
            );
            assert_eq!(lane_outcome("success", &text), "proof_failed");
            assert_eq!(
                crate::lane_result::parse_proof(&text).map(|(w, _, _)| w),
                Some("FAIL".to_string())
            );
        }

        // A written FAIL 0/3 stands without an override and keeps its count.
        let text = "FLOW: checkout PASS FAIL FAIL FAIL\nVERDICT: FAIL 0/3";
        assert_eq!(
            parse(text),
            Some((Verdict::Fail, "VERDICT: FAIL 0/3".into()))
        );
        assert_eq!(
            crate::lane_result::parse_proof(text),
            Some(("FAIL".to_string(), Some(0), Some(3)))
        );

        // First run passes, then 0 of 5 loops pass -> FAIL.
        let text = "FLOW: checkout PASS FAIL FAIL FAIL FAIL FAIL\nVERDICT: FLAKY";
        assert_eq!(parse(text).unwrap().0, Verdict::Fail);

        // First run passes, then some repeat loops pass -> FLAKY (not FAIL).
        for line in [
            "FLOW: checkout PASS PASS FAIL FAIL",
            "FLOW: checkout PASS FAIL PASS FAIL",
            "FLOW: checkout PASS FAIL FAIL PASS",
        ] {
            let text = format!("{line}\nVERDICT: PASS");
            let (v, shown) = parse(&text).unwrap();
            assert_eq!(v, Verdict::Flaky, "{line}");
            assert_eq!(
                shown,
                "VERDICT: FLAKY - atr override, the agent wrote pass: checkout failed and passed"
            );
            assert_eq!(lane_outcome("success", &text), "proof_flaky");
            let text = format!("{line}\nVERDICT: FLAKY 1/3");
            assert_eq!(
                parse(&text),
                Some((Verdict::Flaky, "VERDICT: FLAKY 1/3".into()))
            );
        }

        // Phase-labelled lines: all loops failing is FAIL even when an earlier
        // run (`full` or its `rerun`) passed; any loop passing is FLAKY.
        for (line, want) in [
            (
                "FLOW: checkout full PASS loop1 FAIL loop2 FAIL loop3 FAIL",
                FlowStatus::Fail,
            ),
            (
                "FLOW: checkout full PASS loops FAIL FAIL FAIL",
                FlowStatus::Fail,
            ),
            (
                "FLOW: checkout full FAIL rerun PASS loop1 FAIL loop2 FAIL loop3 FAIL",
                FlowStatus::Fail,
            ),
            (
                "FLOW: checkout loop1 FAIL loop2 FAIL loop3 FAIL",
                FlowStatus::Fail,
            ),
            (
                "FLOW: checkout loops FAIL FAIL FAIL rerun PASS",
                FlowStatus::Fail,
            ),
            (
                "FLOW: checkout loops FAIL FAIL FAIL re-run PASS",
                FlowStatus::Fail,
            ),
            (
                "FLOW: checkout loops FAIL FAIL FAIL retry PASS",
                FlowStatus::Fail,
            ),
            (
                "FLOW: checkout loop1 FAIL loop2 FAIL rerun PASS",
                FlowStatus::Fail,
            ),
            (
                "FLOW: checkout full PASS loop1 PASS loop2 FAIL loop3 FAIL",
                FlowStatus::Flaky,
            ),
            (
                "FLOW: checkout full PASS loop1 FAIL loop2 PASS loop3 FAIL",
                FlowStatus::Flaky,
            ),
            (
                "FLOW: checkout loop1 PASS loop2 FAIL loop3 FAIL",
                FlowStatus::Flaky,
            ),
            (
                "FLOW: checkout full PASS loop1 PASS loop2 PASS loop3 PASS",
                FlowStatus::Pass,
            ),
        ] {
            let fl = flows(line);
            assert_eq!(fl.len(), 1, "{line}");
            assert_eq!(fl[0].status(), want, "{line}");
        }

        // A rerun/retry after failing loops does not become a passing loop,
        // and loop-only all-fail lines report "failed every repeat loop".
        for (flow_line, want_reason) in [
            (
                "FLOW: checkout loops FAIL FAIL FAIL rerun PASS",
                "checkout failed every repeat loop",
            ),
            (
                "FLOW: checkout loop1 FAIL loop2 FAIL",
                "checkout failed every repeat loop",
            ),
            (
                "FLOW: checkout full FAIL loop1 FAIL loop2 FAIL",
                "checkout failed every attempt",
            ),
        ] {
            let text = format!("{flow_line}\nVERDICT: FLAKY");
            let (v, shown) = parse(&text).unwrap();
            assert_eq!(v, Verdict::Fail, "{flow_line}");
            assert_eq!(
                shown,
                format!("VERDICT: FAIL - atr override, the agent wrote flaky: {want_reason}"),
                "{flow_line}"
            );
        }

        // Mixed lane names never-passed, failed-every-repeat-loop, and flaky flows.
        let text = "\
FLOW: a PASS
FLOW: b FAIL FAIL
FLOW: c PASS FAIL FAIL FAIL
FLOW: d FAIL PASS
VERDICT: PASS";
        let (v, shown) = parse(text).unwrap();
        assert_eq!(v, Verdict::Fail);
        assert_eq!(
            shown,
            "VERDICT: FAIL - atr override, the agent wrote pass: b failed every attempt; c failed every repeat loop; d failed and passed"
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

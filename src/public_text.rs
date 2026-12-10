//! Text atr publishes (#408): issue and pull request comments, review lane
//! verdicts, pull request titles and bodies, commit messages, hub comments
//! and commit status descriptions. Repositories can be public, so before any
//! of it leaves the machine [`scrub`] swaps internal details for neutral
//! words: tailnet DNS names, Tailscale addresses, home folders with an
//! account name, internal rule ids, task keys holding a chat id, personal
//! mail addresses, chat tokens and webhooks, and this machine's own host
//! name. The shapes match `tests/public-hygiene.patterns`
//! (a test runs scrubbed bodies through `tests/public-hygiene.sh --stdin`).
//! Pure apart from reading the host name once.

use std::sync::OnceLock;

/// What a host name or a tailnet DNS name becomes.
pub const HOST: &str = "<host>";
/// What a Tailscale address (`100.64.0.0/10`) becomes.
pub const TAILNET_IP: &str = "<tailnet-ip>";
/// What an internal rule id (`E-<WORDS>-<digits>`) becomes.
pub const RULE_ID: &str = "<rule-id>";
/// What a task key's chat id (`tg` and six or more digits) becomes.
pub const CHAT_KEY: &str = "tg<chat-id>";
/// What `/Users/<name>` or `/home/<name>` becomes.
pub const HOME: &str = "~";
/// What a personal mail address becomes.
pub const EMAIL: &str = "<email>";
/// What a Telegram bot token or a Slack token becomes.
pub const TOKEN: &str = "<token>";
/// What a Slack webhook (`hooks.slack.com/services/…`) becomes.
pub const WEBHOOK: &str = "<webhook>";
/// Mail domains whose addresses are personal (as in the hygiene patterns).
const MAIL_DOMAINS: [&str; 8] = [
    "gmail",
    "googlemail",
    "icloud",
    "outlook",
    "hotmail",
    "yahoo",
    "proton",
    "protonmail",
];

/// [`scrub_with`] this machine's host name.
pub fn scrub(text: &str) -> String {
    scrub_with(text, local_names())
}

/// `text` with every internal detail above replaced, and each of `names`
/// (host names, matched as whole words, any case) replaced by [`HOST`].
/// Names shorter than two characters are ignored; longer names are tried
/// first, so `host-a-2` is not cut to `<host>-2` by `host-a`. Idempotent: a
/// name is not matched inside a placeholder such as `<host>`.
/// A one-line public field (a commit status description, a lane's failure
/// reason): escapes and controls removed first (so a token split by an
/// escape is whole again), worker names replaced, scrubbed, and only then
/// cut to `max` characters, so a cut never leaves part of a name.
pub fn public_line(text: &str, workers: &[String], max: usize) -> String {
    let clean = crate::triage::sanitize_comment_max(text, usize::MAX);
    let named = scrub_names_as(&clean, workers, "<worker>");
    scrub(&named).chars().take(max).collect()
}

pub fn scrub_with(text: &str, names: &[String]) -> String {
    scrub_names_as(text, names, HOST)
}

/// [`scrub_with`], writing `word` for each of `names`.
pub fn scrub_names_as(text: &str, names: &[String], word: &str) -> String {
    let mut names: Vec<&str> = names
        .iter()
        .map(|n| n.trim())
        .filter(|n| n.len() >= 2 && n.is_ascii())
        .collect();
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        match match_at(b, i, &names, word) {
            Some((end, rep)) => {
                out.push_str(&text[copied..i]);
                out.push_str(rep);
                i = end;
                copied = end;
            }
            None => i += 1,
        }
    }
    out.push_str(&text[copied..]);
    out
}

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn is_host_char(c: u8) -> bool {
    is_word(c) || c == b'.' || c == b'-'
}

/// No word character at `i` (the end of a match), so a match is whole.
fn word_ends(b: &[u8], i: usize) -> bool {
    b.get(i).is_none_or(|&c| !is_word(c))
}

/// The match starting at `i`, as its end and its replacement. Every match
/// starts on an ASCII byte, so `i` and the end are char boundaries.
fn match_at<'w>(b: &[u8], i: usize, names: &[&str], word: &'w str) -> Option<(usize, &'w str)> {
    let prev = i.checked_sub(1).map(|p| b[p]);
    let after_word = prev.is_some_and(is_word);
    if !prev.is_some_and(is_host_char) && is_host_char(b[i]) {
        if let Some(end) = tailnet_name(b, i) {
            return Some((end, HOST));
        }
    }
    if after_word {
        return None;
    }
    if !prev.is_some_and(is_mail_char) {
        if let Some(end) = email(b, i) {
            return Some((end, EMAIL));
        }
    }
    if let Some(end) = bot_token(b, i).or_else(|| slack_token(b, i)) {
        return Some((end, TOKEN));
    }
    if let Some(end) = slack_webhook(b, i) {
        return Some((end, WEBHOOK));
    }
    if let Some(end) = tailnet_ip(b, i) {
        return Some((end, TAILNET_IP));
    }
    if let Some(end) = rule_id(b, i) {
        return Some((end, RULE_ID));
    }
    if let Some(end) = chat_key(b, i) {
        return Some((end, CHAT_KEY));
    }
    if !prev.is_some_and(is_host_char) {
        if let Some(end) = home(b, i) {
            return Some((end, HOME));
        }
    }
    for n in names {
        let end = i + n.len();
        let placeholder = prev == Some(b'<') && b.get(end) == Some(&b'>');
        if b.len() >= end
            && b[i..end].eq_ignore_ascii_case(n.as_bytes())
            && word_ends(b, end)
            && !placeholder
        {
            return Some((end, word));
        }
    }
    None
}

fn is_mail_char(c: u8) -> bool {
    is_host_char(c) || c == b'%' || c == b'+'
}

/// The end of the run from `i` of bytes `ok` accepts.
fn run_end(b: &[u8], i: usize, ok: impl Fn(u8) -> bool) -> usize {
    let mut j = i;
    while j < b.len() && ok(b[j]) {
        j += 1;
    }
    j
}

/// `<local>@<personal mail domain>.com|.me` from `i`.
fn email(b: &[u8], i: usize) -> Option<usize> {
    let at = run_end(b, i, is_mail_char);
    if at == i || b.get(at) != Some(&b'@') {
        return None;
    }
    let d = at + 1;
    let dot = run_end(b, d, |c| c.is_ascii_alphabetic());
    let domain = std::str::from_utf8(&b[d..dot]).ok()?.to_ascii_lowercase();
    if !MAIL_DOMAINS.contains(&domain.as_str()) || b.get(dot) != Some(&b'.') {
        return None;
    }
    let end = run_end(b, dot + 1, |c| c.is_ascii_alphabetic());
    let tld = std::str::from_utf8(&b[dot + 1..end]).ok()?;
    (["com", "me"].contains(&tld) && word_ends(b, end)).then_some(end)
}

fn is_token_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

/// A Telegram bot token, `<8-10 digits>:AA<30 or more>`, from `i`. The
/// sample token from the Telegram docs is not one.
fn bot_token(b: &[u8], i: usize) -> Option<usize> {
    const SAMPLE: &[u8] = b"AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw";
    let colon = digits(b, i, 10)?;
    if colon - i < 8 || !b[colon..].starts_with(b":AA") || b[colon + 1..].starts_with(SAMPLE) {
        return None;
    }
    let end = run_end(b, colon + 3, is_token_char);
    (end - (colon + 3) >= 30).then_some(end)
}

/// A Slack token, `xox[abpr]-<6 or more digits>-…`, from `i`.
fn slack_token(b: &[u8], i: usize) -> Option<usize> {
    let rest = &b[i..];
    if rest.len() < 5 || !rest.starts_with(b"xox") || !b"abpr".contains(&rest[3]) || rest[4] != b'-'
    {
        return None;
    }
    let dash = digits(b, i + 5, usize::MAX)?;
    (dash - (i + 5) >= 6 && b.get(dash) == Some(&b'-')).then(|| run_end(b, dash, is_token_char))
}

/// `hooks.slack.com/services/…` or `…/workflows/…` from `i`, to the end of
/// the URL path.
fn slack_webhook(b: &[u8], i: usize) -> Option<usize> {
    let rest = &b[i..];
    let base = [
        b"hooks.slack.com/services/".as_slice(),
        b"hooks.slack.com/workflows/".as_slice(),
    ]
    .into_iter()
    .find(|p| rest.starts_with(p))?
    .len();
    Some(run_end(b, i + base, |c| is_token_char(c) || c == b'/'))
}

/// A run of host characters from `i` holding `.ts.net` as a whole label:
/// the run up to the end of that `.ts.net`.
fn tailnet_name(b: &[u8], i: usize) -> Option<usize> {
    const SUFFIX: &[u8] = b".ts.net";
    let mut j = i;
    while j < b.len() && is_host_char(b[j]) {
        j += 1;
    }
    (i..j.saturating_sub(SUFFIX.len() - 1))
        .find(|&k| {
            k + SUFFIX.len() <= j
                && b[k..k + SUFFIX.len()].eq_ignore_ascii_case(SUFFIX)
                && word_ends(b, k + SUFFIX.len())
        })
        .map(|k| k + SUFFIX.len())
}

/// Digits from `i`: their end, when 1 to `max` of them.
fn digits(b: &[u8], i: usize, max: usize) -> Option<usize> {
    let mut j = i;
    while j < b.len() && b[j].is_ascii_digit() {
        j += 1;
    }
    (j > i && j - i <= max).then_some(j)
}

/// `100.<64..127>.<n>.<n>` from `i`.
fn tailnet_ip(b: &[u8], i: usize) -> Option<usize> {
    let mut parts = [0u32; 4];
    let mut j = i;
    for (n, part) in parts.iter_mut().enumerate() {
        if n > 0 {
            if b.get(j) != Some(&b'.') {
                return None;
            }
            j += 1;
        }
        let end = digits(b, j, 3)?;
        *part = std::str::from_utf8(&b[j..end]).ok()?.parse().ok()?;
        j = end;
    }
    (parts[0] == 100 && (64..=127).contains(&parts[1]) && word_ends(b, j)).then_some(j)
}

/// `E-<WORDS>(-<WORD>)*-<digits>` (three or more digits) from `i`.
fn rule_id(b: &[u8], i: usize) -> Option<usize> {
    if !b[i..].starts_with(b"E-") {
        return None;
    }
    let mut j = i + 2;
    let start = j;
    while j < b.len() && b[j].is_ascii_uppercase() {
        j += 1;
    }
    if j == start {
        return None;
    }
    let mut best = None;
    while b.get(j) == Some(&b'-') {
        let g = j + 1;
        let mut k = g;
        while k < b.len() && (b[k].is_ascii_uppercase() || b[k].is_ascii_digit()) {
            k += 1;
        }
        if k == g {
            break;
        }
        if k - g >= 3 && b[g..k].iter().all(u8::is_ascii_digit) && word_ends(b, k) {
            best = Some(k);
        }
        j = k;
    }
    best
}

/// `tg`, an optional `-`, six or more digits, and a topic's `_t<digits>`
/// if there is one (`tg<chat>_t<thread>`), from `i`.
fn chat_key(b: &[u8], i: usize) -> Option<usize> {
    if !b[i..].starts_with(b"tg") {
        return None;
    }
    let mut j = i + 2;
    if b.get(j) == Some(&b'-') {
        j += 1;
    }
    let mut end = digits(b, j, usize::MAX)?;
    if end - j < 6 {
        return None;
    }
    if b[end..].starts_with(b"_t") {
        if let Some(t) = digits(b, end + 2, usize::MAX) {
            end = t;
        }
    }
    word_ends(b, end).then_some(end)
}

/// `/Users/<name>` or `/home/<name>` from `i`.
fn home(b: &[u8], i: usize) -> Option<usize> {
    let rest = &b[i..];
    let base = [b"/Users/".as_slice(), b"/home/".as_slice()]
        .into_iter()
        .find(|p| rest.starts_with(p))?
        .len();
    let mut j = i + base;
    while j < b.len() && is_host_char(b[j]) {
        j += 1;
    }
    (j > i + base).then_some(j)
}

/// This machine's host name and its first label, as [`scrub`] uses them.
/// Empty in unit tests, so their output does not depend on the machine.
pub fn local_names() -> &'static [String] {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        if cfg!(test) {
            return Vec::new();
        }
        names_of(&crate::selfheal::hostname())
    })
}

/// The names a host name stands for: itself and its first label, without
/// placeholders such as `localhost`.
pub fn names_of(hostname: &str) -> Vec<String> {
    let full = hostname.trim().trim_end_matches('.').to_string();
    let short = full.split('.').next().unwrap_or("").to_string();
    let mut v: Vec<String> = Vec::new();
    for n in [full, short] {
        let generic = ["localhost", "unknown", "local"].contains(&n.to_ascii_lowercase().as_str());
        if n.len() >= 3 && !generic && !v.contains(&n) {
            v.push(n);
        }
    }
    // The longer name first, so `host-a.lan` is not cut to `<host>.lan`.
    v.sort_by_key(|n| std::cmp::Reverse(n.len()));
    v
}

#[cfg(test)]
mod tests;

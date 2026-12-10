//! Text atr publishes (#408): issue and pull request comments, review lane
//! verdicts, pull request titles and bodies, commit messages, hub comments
//! and commit status descriptions. Repositories can be public, so before any
//! of it leaves the machine [`scrub`] swaps internal details for neutral
//! words: tailnet DNS names, Tailscale addresses, home folders with an
//! account name, internal rule ids, task keys holding a chat id, and this
//! machine's own host name. The shapes match `tests/public-hygiene.patterns`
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

/// [`scrub_with`] this machine's host name.
pub fn scrub(text: &str) -> String {
    scrub_with(text, local_names())
}

/// `text` with every internal detail above replaced, and each of `names`
/// (host names, matched as whole words, any case) replaced by [`HOST`].
/// Names shorter than three characters are ignored so a short worker name
/// does not eat ordinary words. Idempotent.
pub fn scrub_with(text: &str, names: &[String]) -> String {
    scrub_names_as(text, names, HOST)
}

/// [`scrub_with`], writing `word` for each of `names`.
pub fn scrub_names_as(text: &str, names: &[String], word: &str) -> String {
    let names: Vec<&str> = names
        .iter()
        .map(|n| n.trim())
        .filter(|n| n.len() >= 3 && n.is_ascii())
        .collect();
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
        if b.len() >= end && b[i..end].eq_ignore_ascii_case(n.as_bytes()) && word_ends(b, end) {
            return Some((end, word));
        }
    }
    None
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

/// `tg`, an optional `-`, six or more digits, from `i`.
fn chat_key(b: &[u8], i: usize) -> Option<usize> {
    if !b[i..].starts_with(b"tg") {
        return None;
    }
    let mut j = i + 2;
    if b.get(j) == Some(&b'-') {
        j += 1;
    }
    let end = digits(b, j, usize::MAX)?;
    (end - j >= 6 && word_ends(b, end)).then_some(end)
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

//! Entry points for the cargo-fuzz targets under `fuzz/` (#557).
//!
//! Built only with `--cfg fuzzing`, which `cargo fuzz` sets, so the crate's
//! normal API does not grow. Each function feeds one input to a family of
//! parsers and checks what must hold for any input; a panic is a finding.
//! The property tests in `src/parser_props.rs` cover the same parsers in
//! `cargo test`.

/// The final-answer parsers: a lane's `VERDICT:` line, the review lane
/// comment, the proof result, the driver review JSON and the proof credit
/// file.
pub fn verdict(text: &str) {
    if let Some((_, line)) = crate::lane_verdict::parse(text) {
        assert!(line.chars().count() <= 200, "verdict line too long");
    }
    let (_, findings) = crate::review_lane::parse(text);
    // The review lane drops these marks before it looks for `VERDICT:`.
    let bare: String = text
        .chars()
        .filter(|c| !matches!(c, '*' | '_' | '`' | '#' | '>'))
        .collect();
    assert!(!findings.is_empty() || bare.to_ascii_uppercase().contains("VERDICT"));
    if let Some((_, Some(n), Some(m))) = crate::lane_result::parse_proof(text) {
        assert!(m > 0 && n <= m, "loop count {n}/{m}");
    }
    let _ = crate::review::parse_verdict(text);
    let suite = ["login".to_string(), "checkout".to_string()];
    let p = crate::proof_credit::parse_progress(text, &suite);
    assert!(
        p.passed.is_disjoint(&p.failed),
        "a flow run both passed and failed"
    );
}

/// Provider stdout: the first byte picks the provider kind, the rest is the
/// stream.
pub fn provider_stream(data: &[u8]) {
    const KINDS: &[&str] = &[
        "claude", "grok", "cursor", "codex", "gemini", "opencode", "agy",
    ];
    let Some((&k, rest)) = data.split_first() else {
        return;
    };
    let kind = KINDS[usize::from(k) % KINDS.len()];
    let Ok(text) = std::str::from_utf8(rest) else {
        return;
    };
    for line in text.lines() {
        let _ = crate::providers::parse_line(kind, line);
        let _ = crate::live_state::stream_line_waits(kind, line);
    }
    let _ = crate::providers::parse_blob(kind, text);
}

/// GitHub labels and label settings: one label per line, and the whole
/// input as a comma-separated list.
pub fn labels(text: &str) {
    let labels: Vec<&str> = text.lines().collect();
    let parsed = crate::config::parse_labels(text);
    assert_eq!(
        crate::config::parse_labels(&parsed.join(",")),
        parsed,
        "parse_labels is not stable"
    );
    let _ = crate::task::needs_from_labels(&labels);
    let _ = crate::task::overrides_from_labels(&labels);
    let _ = crate::task::task_needs(text, text);
    let _ = crate::task::parse_needs(&labels);
    let _ = crate::hub::router::difficulty_from_labels(&labels);
    let _ = crate::proof_scope::pr_from_labels(text);
    for l in &labels {
        let _ = crate::hub_config::lane_of_label(l);
    }
}

/// `config.toml` text, and the duration and size values inside it.
pub fn config(text: &str) {
    let _ = crate::config::parse_config_toml(text);
    let _ = crate::duration::parse_duration(text);
    let _ = crate::duration::parse_bytes(text);
}

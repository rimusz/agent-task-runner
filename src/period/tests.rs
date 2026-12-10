use super::*;

/// `(value, label, selected)` of each `<option>` in the `<select id="{id}">` of `page`.
fn options(page: &str, id: &str) -> Vec<(String, String, bool)> {
    let open = format!("<select id=\"{id}\"");
    let at = page.find(&open).unwrap_or_else(|| panic!("no {open}"));
    let body = &page[at..];
    let body = &body[..body.find("</select>").unwrap()];
    body.split("<option")
        .skip(1)
        .map(|o| {
            let value = o
                .split("value=\"")
                .nth(1)
                .and_then(|v| v.split('"').next())
                .unwrap_or("")
                .to_string();
            let head = &o[..o.find('>').unwrap()];
            let label = o[o.find('>').unwrap() + 1..o.find("</option>").unwrap()].to_string();
            (value, label, head.contains("selected"))
        })
        .collect()
}

fn shared_options() -> Vec<(String, String, bool)> {
    CHOICES
        .iter()
        .map(|c| (c.token().to_string(), c.label().to_string(), *c == DEFAULT))
        .collect()
}

#[test]
fn the_choices_are_24_hours_7_days_30_days_and_custom() {
    let t: Vec<_> = CHOICES.iter().map(|c| (c.token(), c.label())).collect();
    assert_eq!(
        t,
        [
            ("24h", "24 hours"),
            ("7d", "7 days"),
            ("30d", "30 days"),
            ("custom", "Custom")
        ]
    );
    assert_eq!(DEFAULT, Choice::Hours24);
    assert_eq!(FIXED, [Choice::Hours24, Choice::Days7, Choice::Days30]);
    assert_eq!(tokens_line(), "24h, 7d, 30d or custom");
    assert_eq!(labels_line(), "24 hours, 7 days, 30 days or Custom");
    for c in CHOICES {
        assert_eq!(Choice::parse(c.token()), Some(c));
        assert_eq!(Choice::parse(c.label()), Some(c));
        assert_eq!(Choice::parse(&c.label().to_uppercase()), Some(c));
    }
    // The old words still get an answer, as their shared choice.
    for (old, c) in [
        ("today", Choice::Hours24),
        ("Today", Choice::Hours24),
        ("1d", Choice::Hours24),
        ("week", Choice::Days7),
        ("month", Choice::Days30),
        ("this month", Choice::Days30),
        ("this_month", Choice::Days30),
    ] {
        assert_eq!(Choice::parse(old), Some(c), "{old}");
    }
    assert_eq!(Choice::parse("1y"), None);
    // A bare number can be a repo name (`/tasks 7` keeps its old meaning there).
    assert_eq!(Choice::parse("7"), None);
    assert_eq!(Choice::parse("30"), None);
    assert_eq!(Choice::parse("-1d"), None);
    assert_eq!(Choice::parse("this-month"), Some(Choice::Days30));
    assert_eq!(Choice::parse(""), None);
    let now = crate::clock::utc(2026, 12, 10, 12, 0, 0);
    assert_eq!(
        Choice::Hours24.since(now),
        Some(crate::clock::utc(2026, 12, 9, 12, 0, 0))
    );
    assert_eq!(Choice::Custom.since(now), None);
}

/// The hub dashboard picker, its saved-choice list and its first choice come
/// from [`CHOICES`] and [`DEFAULT`].
#[test]
fn the_hub_page_picker_is_the_shared_list() {
    let page = include_str!("../hub_dashboard.html");
    assert_eq!(options(page, "period"), shared_options());
    let tokens: Vec<String> = CHOICES
        .iter()
        .map(|c| format!("\"{}\"", c.token()))
        .collect();
    assert!(
        page.contains(&format!("const PERIODS = [{}];", tokens.join(", "))),
        "PERIODS"
    );
    assert!(page.contains(&format!(
        "const range = {{period: \"{}\", from: \"\", to: \"\"}};",
        DEFAULT.token()
    )));
}

/// `/hub.json?period=` answers every choice, and no period is the default.
#[test]
fn the_hub_api_reads_the_shared_list() {
    use crate::hub::history::Range;
    let now = crate::clock::utc(2026, 12, 10, 12, 0, 0);
    for c in CHOICES {
        let q = format!("period={}&from=2026-12-01&to=2026-12-03", c.token());
        let r = Range::from_query(Some(&q), now).unwrap();
        assert_eq!(r.period(), c.token());
        if c != Choice::Custom {
            assert_eq!(r.label(), c.phrase());
        }
    }
    assert_eq!(
        Range::from_query(None, now).unwrap().period(),
        DEFAULT.token()
    );
    let err = Range::from_query(Some("period=1y"), now)
        .unwrap_err()
        .to_string();
    assert!(err.contains(&tokens_line()), "{err}");
}

/// The machine page's usage picker and its task window filter.
#[test]
fn the_machine_page_uses_the_shared_list() {
    let page = include_str!("../dashboard.html");
    assert_eq!(options(page, "period"), shared_options());
    let window: Vec<(String, String)> = options(page, "windowFilter")
        .into_iter()
        .map(|(v, l, _)| (v, l))
        .collect();
    let mut want = vec![(String::new(), "all".to_string())];
    want.extend(FIXED.iter().map(|c| {
        let hours = c.span().unwrap().as_secs() / 3600;
        (hours.to_string(), c.label().to_string())
    }));
    assert_eq!(window, want);
}

/// `atr usage`, the MCP tool and the machine page resolve the same windows.
#[test]
fn usage_reads_the_shared_list() {
    use crate::usage::{default_period, parse_period, resolve, Period};
    for c in FIXED {
        let p = parse_period(c.token()).unwrap();
        assert_eq!(Some(p.clone()), Period::from_choice(c));
        assert_eq!(p.choice(), Some(c));
        assert_eq!(p.phrase(), c.phrase());
    }
    assert_eq!(Some(default_period()), Period::from_choice(DEFAULT));
    assert_eq!(resolve(None, None, None, None).unwrap(), default_period());
    assert!(cli_help().contains(&tokens_line()));
    assert!(cli_help().contains(&format!("default {}", DEFAULT.token())));
    let mcp = include_str!("../mcp.rs");
    assert!(mcp.contains("crate::period::cli_help()"));
    assert!(!mcp.contains("today, 7d"));
}

use super::*;

fn hosts(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(n, v)| (n.to_string(), v.to_string()))
        .collect()
}

#[test]
fn a_host_is_on_the_hub_release_when_the_numbers_match() {
    assert!(on_hub("0.1.82", "0.1.82"));
    assert!(on_hub("0.1.82 (abc1234)", "0.1.82"));
    assert!(on_hub("v0.1.82", "0.1.82 (def)"));
    assert!(!on_hub("0.1.81", "0.1.82"));
    // The same parser as behind/ahead: these are the hub's release too.
    assert!(on_hub("0.1.82+git", "0.1.82"));
    assert!(on_hub("V0.1.82", "0.1.82"));
    assert!(on_hub("0.1.82-rc1", "0.1.82"));
    assert!(on_hub("dev", "dev"));
    assert!(!on_hub("dev", "0.1.82"));
    assert!(!on_hub("", "0.1.82"));
    assert_eq!(label("0.1.82 (abc)", "0.1.82"), "atr 0.1.82");
    assert_eq!(label("0.1.81", "0.1.82"), "atr 0.1.81 (behind the hub)");
    assert_eq!(label("0.1.83", "0.1.82"), "atr 0.1.83 (ahead of the hub)");
    assert_eq!(label("dev", "0.1.82"), "atr dev (not the hub's 0.1.82)");
    assert_eq!(label("", "0.1.82"), "atr version unknown");
}

#[test]
fn the_summary_counts_hosts_not_on_the_hub_release() {
    let all = summary(
        "0.1.82",
        &hosts(&[("host-a", "0.1.82"), ("host-b", "0.1.82 (abc)")]),
    );
    assert_eq!(all["text"], "all hosts on 0.1.82");
    assert_eq!(all["all_on"], true);
    assert_eq!(
        status_line(&all).unwrap(),
        "hub versions: all hosts on 0.1.82"
    );

    let one = summary(
        "0.1.82",
        &hosts(&[("host-a", "0.1.82"), ("host-b", "0.1.81")]),
    );
    assert_eq!(one["text"], "1 host not on 0.1.82");
    assert_eq!(one["all_on"], false);
    assert_eq!(one["off"][0]["skew"], "behind");
    assert_eq!(
        status_line(&one).unwrap(),
        "hub versions: 1 host not on 0.1.82: host-b atr 0.1.81 (behind the hub)"
    );

    let mixed = summary(
        "0.1.82",
        &hosts(&[("host-a", "0.1.81"), ("host-b", "0.1.83"), ("host-c", "")]),
    );
    assert_eq!(mixed["text"], "2 hosts not on 0.1.82 · 1 unknown");
    assert_eq!(
        off_list(&mixed),
        [
            "host-a atr 0.1.81 (behind the hub)",
            "host-b atr 0.1.83 (ahead of the hub)",
            "host-c atr version unknown"
        ]
    );
    // Only unknown: everyone who answered is on it, and it says so.
    let unk = summary("0.1.82", &hosts(&[("host-a", "0.1.82"), ("host-b", "")]));
    assert_eq!(unk["text"], "all hosts on 0.1.82 · 1 unknown");
    assert_eq!(unk["all_on"], false);
    assert!(status_line(&Value::Null).is_none());
}

#[test]
fn hosts_lines_say_the_same_on_a_hub_and_on_a_worker() {
    let one = summary(
        "0.1.82",
        &hosts(&[("host-a", "0.1.82"), ("host-b", "0.1.81")]),
    );
    assert_eq!(
        hosts_lines(Some(&one), "0.1.82", ""),
        [
            "Versions: hub atr 0.1.82 · 1 host not on 0.1.82",
            "   host-b atr 0.1.81 (behind the hub)"
        ]
    );
    assert_eq!(
        hosts_lines(None, "0.1.81", "0.1.82"),
        ["This host: atr 0.1.81 (behind the hub) · hub atr 0.1.82"]
    );
    assert_eq!(
        hosts_lines(None, "0.1.82 (abc)", ""),
        ["This host: atr 0.1.82"]
    );
}

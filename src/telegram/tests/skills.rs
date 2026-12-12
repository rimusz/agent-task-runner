//! `/skills`, `/skill` and the local skills in the assistant's prompt (#402, part C).
use super::*;

fn say(shared: &Shared, text: &str) -> Outgoing {
    handle_update(shared, &tg_msg(text)).unwrap().remove(0)
}

#[test]
fn skills_off_answer_off_and_read_no_folder() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    assert_eq!(say(&shared, "/skills").text, skills_cmds::SKILLS_OFF);
    assert_eq!(say(&shared, "/skill release").text, skills_cmds::SKILLS_OFF);
    let cfg = shared.config.read().unwrap().clone();
    let mut prefix = String::new();
    extend_assistant_prefix(&cfg, &mut prefix);
    assert!(!prefix.contains("## Local skills"));
}

#[test]
fn skills_on_list_show_and_reach_the_prompt() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let skills = tempfile::tempdir().unwrap();
    std::fs::write(
        skills.path().join("release.md"),
        "---\ndescription: How to cut a release\n---\n# Release\n1. tag\n2. push\n",
    )
    .unwrap();
    let shared = harness_shared_with(&format!(
        "[telegram.skills]\nenabled = true\ndir = \"{}\"\n",
        skills.path().display()
    ));
    let list = say(&shared, "/skills");
    assert!(
        list.text.contains("• release — How to cut a release"),
        "{}",
        list.text
    );
    let one = say(&shared, "/skill release");
    assert!(one.text.contains("1. tag"), "{}", one.text);
    assert!(say(&shared, "/skill nope")
        .text
        .starts_with("no skill nope"));
    assert_eq!(say(&shared, "/skill").text, "usage: /skill <name>");
    let cfg = shared.config.read().unwrap().clone();
    let mut prefix = String::new();
    extend_assistant_prefix(&cfg, &mut prefix);
    assert!(
        prefix.contains("- `release`: How to cut a release"),
        "{prefix}"
    );
    let help = tap(&shared, "hp:admin");
    assert!(help.text.contains("/skills"), "{}", help.text);
}

#[test]
fn with_owners_listed_only_an_owner_reads_skills() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let skills = tempfile::tempdir().unwrap();
    let shared = harness_shared_with(&format!(
        "[telegram.skills]\nenabled = true\ndir = \"{}\"\n[telegram.agent]\nenabled = true\n[[telegram.agent.owner]]\nname = \"owner\"\ntelegram = 7\n",
        skills.path().display()
    ));
    assert!(say(&shared, "/skills").text.contains("only an owner"));
}

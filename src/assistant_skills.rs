//! The assistant's local skills (#402, part C): a folder of small markdown
//! how-tos the operator writes for this host (release steps,
//! troubleshooting, how to cut a pull request). While
//! `[telegram.skills] enabled` is on, they are copied into the assistant's
//! workspace under `knowledge/local-skills/` before each turn, next to the
//! built-in knowledge pack, and the cached prompt prefix lists each one with
//! its description so the assistant reads the one a question needs.
//!
//! Off (the default) the folder is never read. The folder is read-only to
//! atr: nothing here writes to it, and the chat cannot change it.

use crate::config::Config;
use anyhow::Result;
use std::path::Path;

/// Directory under the assistant workspace (inside the knowledge pack's).
pub const DIR: &str = "knowledge/local-skills";
/// At most this many skills are used (in name order).
pub const MAX_SKILLS: usize = 50;
/// A skill file larger than this is left out (and doctor says so).
pub const MAX_BYTES: u64 = 20 * 1024;
/// The longest description in the prompt list.
const DESCRIPTION_MAX: usize = 160;

pub fn enabled(cfg: &Config) -> bool {
    cfg.telegram.skills.enabled
}

/// One skill: its name (file or folder name), a one-line description and
/// its text (token-shaped strings replaced).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub text: String,
}

/// What reading the folder found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    pub skills: Vec<Skill>,
    /// Files left out, with why (too large, a link, a name atr does not take).
    pub skipped: Vec<String>,
}

fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The description: a `description:` line of a leading `---` block, else
/// the first line of text that is not a heading.
fn description_of(text: &str) -> String {
    let mut lines = text.lines();
    // A front-matter block only when it is closed; else the whole text counts.
    let closed = text.starts_with("---") && text.lines().skip(1).any(|l| l.trim() == "---");
    if closed {
        lines.next();
        for l in lines.by_ref() {
            if l.trim() == "---" {
                break;
            }
            if let Some(d) = l.trim().strip_prefix("description:") {
                return crate::items::clean(d.trim().trim_matches('"'), DESCRIPTION_MAX);
            }
        }
    }
    lines
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#') && *l != "---")
        .map(|l| crate::items::clean(l, DESCRIPTION_MAX))
        .unwrap_or_default()
}

/// Read the skills of `dir`: `<name>.md` files, and `<name>/SKILL.md` in a
/// folder. Links are never followed. A missing folder is no skills.
pub fn read_dir(dir: &Path) -> Result<Found> {
    let mut found = Found::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e.into()),
    };
    let mut candidates: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy().to_string();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            found.skipped.push(format!("{file_name} (a link)"));
            continue;
        }
        if meta.is_dir() {
            let inner = path.join("SKILL.md");
            match std::fs::symlink_metadata(&inner) {
                Ok(m) if m.is_file() => candidates.push((file_name, inner)),
                Ok(m) if m.file_type().is_symlink() => {
                    found.skipped.push(format!("{file_name}/SKILL.md (a link)"))
                }
                _ => {}
            }
        } else if let Some(stem) = file_name.strip_suffix(".md") {
            if meta.is_file() {
                candidates.push((stem.to_string(), path));
            }
        }
    }
    candidates.sort();
    for (name, path) in candidates {
        if !name_ok(&name) {
            found
                .skipped
                .push(format!("{name} (use letters, digits, - and _)"));
            continue;
        }
        // Any case: on a case-insensitive disk `Foo.md` and `foo.md` are one file.
        if found
            .skills
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(&name))
        {
            found.skipped.push(format!("{name} (named twice)"));
            continue;
        }
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if size > MAX_BYTES {
            found
                .skipped
                .push(format!("{name} (over {} KB)", MAX_BYTES / 1024));
            continue;
        }
        if found.skills.len() == MAX_SKILLS {
            found
                .skipped
                .push(format!("{name} (more than {MAX_SKILLS} skills)"));
            continue;
        }
        // One unreadable file (not UTF-8, no permission) is left out; it
        // never empties the whole folder.
        let raw = match std::fs::read_to_string(&path) {
            Ok(r) => r,
            Err(e) => {
                found.skipped.push(format!("{name} (cannot be read: {e})"));
                continue;
            }
        };
        let text = crate::github_auth::redact_secrets(&raw);
        found.skills.push(Skill {
            name,
            description: description_of(&text),
            text,
        });
    }
    Ok(found)
}

/// The skills of this config's folder (empty while off).
pub fn load(cfg: &Config) -> Found {
    if !enabled(cfg) {
        return Found::default();
    }
    match read_dir(&cfg.telegram.skills.dir) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(
                "assistant skills: {} cannot be read: {e:#}",
                cfg.telegram.skills.dir.display()
            );
            Found::default()
        }
    }
}

/// Copy the skills into `workspace` under [`DIR`] as `<name>.md` and drop
/// any file there that is no longer a skill. Never writes through a link.
/// Returns how many files were written. Off, it only removes a [`DIR`] an
/// earlier "on" left in the workspace (the skills folder is not read).
pub fn sync(cfg: &Config, workspace: &Path) -> Result<usize> {
    let root = workspace.join(DIR);
    if !enabled(cfg) {
        if std::fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir()) {
            crate::util::refuse_symlinks_below(workspace, &root)?;
            std::fs::remove_dir_all(&root)?;
        }
        return Ok(0);
    }
    let found = load(cfg);
    crate::util::refuse_symlinks_below(workspace, &root)?;
    std::fs::create_dir_all(&root)?;
    crate::util::refuse_symlinks_below(workspace, &root)?;
    let mut written = 0;
    let keep: Vec<String> = found
        .skills
        .iter()
        .map(|s| format!("{}.md", s.name))
        .collect();
    for entry in std::fs::read_dir(&root)?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !keep.contains(&name) {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
    }
    for s in &found.skills {
        let path = root.join(format!("{}.md", s.name));
        crate::util::refuse_symlinks_below(workspace, &path)?;
        if std::fs::read(&path).ok().as_deref() == Some(s.text.as_bytes()) {
            continue;
        }
        std::fs::write(&path, &s.text)?;
        written += 1;
    }
    Ok(written)
}

/// The cached prompt prefix block while on: each skill with its description.
/// Empty while off. It changes only when the folder changes.
pub fn prompt_lines(cfg: &Config) -> String {
    if !enabled(cfg) {
        return String::new();
    }
    let found = load(cfg);
    if found.skills.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "\n## Local skills\nHow-tos the operator wrote for this host, under `{DIR}/` in this workspace. \
When a question matches one, read it with your file tools and follow it; do not edit them.\n"
    );
    for s in &found.skills {
        out.push_str(&format!("- `{}`: {}\n", s.name, s.description));
    }
    out
}

/// `atr doctor` detail while on: how many skills, and a warning for a
/// missing folder or files left out. None while off.
pub fn doctor_detail(cfg: &Config) -> Option<Result<String, String>> {
    if !enabled(cfg) {
        return None;
    }
    let dir = &cfg.telegram.skills.dir;
    if !dir.is_dir() {
        return Some(Err(format!(
            "[telegram.skills] is on but {} is not a folder",
            dir.display()
        )));
    }
    Some(match read_dir(dir) {
        Ok(f) if f.skipped.is_empty() => Ok(format!("skills: {}", f.skills.len())),
        Ok(f) => Err(format!(
            "skills: {}; left out: {}",
            f.skills.len(),
            f.skipped.join(", ")
        )),
        Err(e) => Err(format!("skills cannot be read: {e:#}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with(dir: &Path, on: bool) -> Config {
        let mut cfg = crate::config::parse_config_toml(
            "repo_path = \"/tmp/x\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
        )
        .unwrap();
        cfg.telegram.skills.enabled = on;
        cfg.telegram.skills.dir = dir.to_path_buf();
        cfg
    }

    #[test]
    fn descriptions_come_from_front_matter_or_the_first_line() {
        assert_eq!(
            description_of("---\nname: x\ndescription: \"Cut a release\"\n---\n# Release\nsteps"),
            "Cut a release"
        );
        assert_eq!(
            description_of("# Release\n\nTag, then push.\nmore"),
            "Tag, then push."
        );
        assert_eq!(description_of("# Only a heading\n"), "");
        assert_eq!(description_of("---\nnot closed\nmore"), "not closed");
    }

    #[test]
    fn the_folder_gives_files_and_skill_folders_and_leaves_out_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::write(
            d.join("release.md"),
            "# Release\nTag and push the release.\n",
        )
        .unwrap();
        std::fs::create_dir(d.join("cut-pr")).unwrap();
        std::fs::write(
            d.join("cut-pr/SKILL.md"),
            "---\ndescription: How to cut a pull request\n---\nsteps\n",
        )
        .unwrap();
        std::fs::write(d.join("notes.txt"), "not a skill").unwrap();
        std::fs::write(d.join("bad name.md"), "x").unwrap();
        std::fs::write(d.join("huge.md"), "x".repeat(MAX_BYTES as usize + 1)).unwrap();
        let token = format!("ghp_{}", "d".repeat(36));
        std::fs::write(d.join("secret.md"), format!("use {token}\n")).unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("x.md"), "outside").unwrap();
        std::os::unix::fs::symlink(outside.path().join("x.md"), d.join("linked.md")).unwrap();

        let f = read_dir(d).unwrap();
        let names: Vec<&str> = f.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["cut-pr", "release", "secret"]);
        assert_eq!(f.skills[0].description, "How to cut a pull request");
        assert_eq!(f.skills[1].description, "Tag and push the release.");
        assert!(!f.skills[2].text.contains(&token), "{}", f.skills[2].text);
        let skipped = f.skipped.join(" | ");
        assert!(skipped.contains("linked.md (a link)"), "{skipped}");
        assert!(skipped.contains("huge (over 20 KB)"), "{skipped}");
        assert!(skipped.contains("bad name (use letters"), "{skipped}");
        assert!(read_dir(&d.join("missing")).unwrap().skills.is_empty());
        // A file that is not UTF-8 is left out alone; a name in another case
        // is the same skill.
        std::fs::write(d.join("broken.md"), [0xff, 0xfe, 0x00]).unwrap();
        // (A folder, so the two names are two entries on any disk.)
        std::fs::create_dir(d.join("RELEASE")).unwrap();
        std::fs::write(d.join("RELEASE/SKILL.md"), "# R\nother\n").unwrap();
        let f = read_dir(d).unwrap();
        let names: Vec<&str> = f.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["RELEASE", "cut-pr", "secret"]);
        let skipped = f.skipped.join(" | ");
        assert!(skipped.contains("broken (cannot be read"), "{skipped}");
        assert!(skipped.contains("release (named twice)"), "{skipped}");
    }

    #[test]
    fn off_reads_nothing_and_on_syncs_and_prunes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("release.md"), "# R\nShip it.\n").unwrap();
        let ws = tempfile::tempdir().unwrap();
        let off = cfg_with(dir.path(), false);
        assert_eq!(prompt_lines(&off), "");
        assert!(load(&off).skills.is_empty());
        assert_eq!(doctor_detail(&off), None);

        assert_eq!(sync(&off, ws.path()).unwrap(), 0);
        assert!(!ws.path().join(DIR).exists(), "off makes nothing");
        let on = cfg_with(dir.path(), true);
        assert_eq!(sync(&on, ws.path()).unwrap(), 1);
        assert_eq!(sync(&on, ws.path()).unwrap(), 0);
        let copied = ws.path().join(DIR).join("release.md");
        assert_eq!(std::fs::read_to_string(&copied).unwrap(), "# R\nShip it.\n");
        let lines = prompt_lines(&on);
        assert!(lines.contains("## Local skills"), "{lines}");
        assert!(lines.contains("- `release`: Ship it."), "{lines}");
        assert_eq!(doctor_detail(&on), Some(Ok("skills: 1".into())));
        // A file the chat left there, and a skill removed from the folder, go.
        std::fs::write(ws.path().join(DIR).join("planted.md"), "x").unwrap();
        std::fs::remove_file(dir.path().join("release.md")).unwrap();
        sync(&on, ws.path()).unwrap();
        assert_eq!(std::fs::read_dir(ws.path().join(DIR)).unwrap().count(), 0);
        assert_eq!(prompt_lines(&on), "");
        // Switched off later: the copies in the workspace go too.
        std::fs::write(dir.path().join("again.md"), "x\n").unwrap();
        sync(&on, ws.path()).unwrap();
        sync(&off, ws.path()).unwrap();
        assert!(!ws.path().join(DIR).exists());
        let gone = cfg_with(&dir.path().join("missing"), true);
        assert!(doctor_detail(&gone)
            .unwrap()
            .unwrap_err()
            .contains("not a folder"));
    }

    #[test]
    fn sync_never_writes_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("release.md"), "x\n").unwrap();
        let on = cfg_with(dir.path(), true);
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("knowledge")).unwrap();
        std::os::unix::fs::symlink(outside.path(), ws.path().join(DIR)).unwrap();
        assert!(sync(&on, ws.path()).is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }
}

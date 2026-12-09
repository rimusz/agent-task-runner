//! Knowledge pack for the chat assistant (#381): the atr docs and skills,
//! built into the binary and written under `knowledge/` in the assistant's
//! worktree before every turn, so it can read them with its own (read-only)
//! file tools. `knowledge/KNOWLEDGE.md` is the maintained entry point
//! (`docs/assistant/KNOWLEDGE.md` in the source).

use anyhow::Result;
use std::path::Path;

/// Directory under the assistant worktree.
pub const DIR: &str = "knowledge";

/// (path under [`DIR`], contents). The `atr-operator` plugin skill is the
/// same file as `skills/atr/SKILL.md` (`tests/skills-sync.sh`).
pub const FILES: &[(&str, &str)] = &[
    (
        "KNOWLEDGE.md",
        include_str!("../../docs/assistant/KNOWLEDGE.md"),
    ),
    ("skills/atr/SKILL.md", crate::skill::SKILL_MD),
    (
        "skills/atr-hub-ops/SKILL.md",
        include_str!("../../skills/atr-hub-ops/SKILL.md"),
    ),
    ("docs/README.md", include_str!("../../README.md")),
    ("docs/CONFIG.md", include_str!("../../docs/CONFIG.md")),
    (
        "docs/HOW-IT-WORKS.md",
        include_str!("../../docs/HOW-IT-WORKS.md"),
    ),
    (
        "docs/TROUBLESHOOTING.md",
        include_str!("../../docs/TROUBLESHOOTING.md"),
    ),
    ("docs/USAGE.md", include_str!("../../docs/USAGE.md")),
    ("docs/HUB.md", include_str!("../../docs/HUB.md")),
    (
        "docs/hub-and-workers.md",
        include_str!("../../docs/hub-and-workers.md"),
    ),
];

/// Write every file that is missing or differs. Returns how many were written.
pub fn sync(workspace: &Path) -> Result<usize> {
    let root = workspace.join(DIR);
    let mut written = 0;
    for (rel, text) in FILES {
        let path = root.join(rel);
        // Never follow a link the agent may have planted: every component
        // under the workspace must be a real dir or file (#381 review).
        refuse_links(workspace, &path)?;
        if std::fs::read(&path).ok().as_deref() == Some(text.as_bytes()) {
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        refuse_links(workspace, &path)?;
        std::fs::write(&path, text)?;
        written += 1;
    }
    Ok(written)
}

/// Error when `path` or any directory between `base` and it is a symlink.
fn refuse_links(base: &Path, path: &Path) -> Result<()> {
    let rel = path.strip_prefix(base).unwrap_or(path);
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                anyhow::bail!("refusing to write through a symlink: {}", cur.display());
            }
        }
    }
    Ok(())
}

/// Stable-prefix lines that point the assistant at the pack.
pub fn prompt_lines() -> String {
    format!(
        "Knowledge (read-only, in this workspace): start with `{DIR}/KNOWLEDGE.md`; full atr docs are \
under `{DIR}/docs/` and skills under `{DIR}/skills/` (atr / atr-operator, atr-hub-ops). Read them \
with your file tools when a question needs detail; do not edit them.\n\
Live state: never guess. Ask atr with `ATR: /diag <command>` lines ({}); atr runs them read-only \
and sends you the output in the next turn, then you explain it.\n",
        super::diag::ALLOWED
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_writes_once_and_repairs_edits() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(sync(dir.path()).unwrap(), FILES.len());
        assert_eq!(sync(dir.path()).unwrap(), 0);
        let k = dir.path().join("knowledge/KNOWLEDGE.md");
        std::fs::write(&k, "edited").unwrap();
        assert_eq!(sync(dir.path()).unwrap(), 1);
        let text = std::fs::read_to_string(&k).unwrap();
        assert!(text.starts_with("# atr assistant knowledge"));
        assert!(dir
            .path()
            .join("knowledge/skills/atr-hub-ops/SKILL.md")
            .exists());
        assert!(dir.path().join("knowledge/docs/CONFIG.md").exists());
    }

    #[test]
    fn sync_never_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join(DIR)).unwrap();
        assert!(sync(dir.path()).is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("knowledge")).unwrap();
        let target = outside.path().join("victim");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("knowledge/KNOWLEDGE.md")).unwrap();
        assert!(sync(dir.path()).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    }

    #[test]
    fn knowledge_map_names_only_files_in_the_pack() {
        let map = FILES[0].1;
        for (rel, _) in FILES {
            assert!(
                map.contains(&format!("`knowledge/{rel}`")),
                "KNOWLEDGE.md must list knowledge/{rel}"
            );
        }
        // Every /diag command the map lists is one atr accepts.
        for cmd in [
            "status",
            "doctor",
            "tasks X --verbose",
            "logs --task X",
            "slots",
            "usage",
            "hub cycles",
            "worker list",
        ] {
            assert!(
                super::super::diag::parse(&format!("/diag {cmd}")).is_ok(),
                "{cmd}"
            );
        }
    }
}

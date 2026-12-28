//! Where a named agent skill is on disk.
use std::path::{Path, PathBuf};

pub fn find_skill_file(root: &Path, name: &str) -> Option<PathBuf> {
    let direct = [
        root.join(format!("{name}.md")),
        root.join(name).join("SKILL.md"),
    ];
    direct.into_iter().find(|path| path.is_file())
}

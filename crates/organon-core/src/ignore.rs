//! Layered ignore logic.
//!
//! Layer 1 — built-in segment list (same as before, matches any component).
//! Layer 2 — extra segments from config `[watch] ignore_segments`.
//! Layer 3 — `.organonignore` file in the watch root (gitignore syntax).

use std::path::Path;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use log::debug;

/// Built-in path segments that are always ignored.
pub const BUILT_IN_SEGMENTS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    ".venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".DS_Store",
    "dist",
    "build",
    ".build",
    ".swiftpm",
    ".next",
    ".nuxt",
];

/// Suffix of the temporary files a source sync writes before renaming them
/// into place. They are never indexed: if the watcher saw one, the rename
/// onto the real file would replace that file's entity (id and history).
pub const SYNC_TEMP_SUFFIX: &str = ".organon-sync";

fn is_builtin_ignored(segment: &str) -> bool {
    BUILT_IN_SEGMENTS.contains(&segment)
        || segment.ends_with(".egg-info")
        || segment.ends_with(SYNC_TEMP_SUFFIX)
}

pub struct IgnoreSet {
    extra_segments: Vec<String>,
    gitignore: Option<Gitignore>,
}

impl IgnoreSet {
    /// Build an IgnoreSet for a given watch root.
    /// - `extra_segments`: from config `[watch] ignore_segments`
    /// - Looks for `.organonignore` in `watch_root`
    pub fn load(watch_root: &Path, extra_segments: &[String]) -> Self {
        let gitignore = Self::load_organonignore(watch_root);
        Self {
            extra_segments: extra_segments.to_vec(),
            gitignore,
        }
    }

    fn load_organonignore(root: &Path) -> Option<Gitignore> {
        let file = root.join(".organonignore");
        if !file.exists() {
            return None;
        }
        let mut builder = GitignoreBuilder::new(root);
        if let Some(e) = builder.add(file.clone()) {
            debug!(".organonignore add error: {e:?}");
            return None;
        }
        match builder.build() {
            Ok(gi) => {
                debug!("loaded .organonignore from {}", file.display());
                Some(gi)
            }
            Err(e) => {
                debug!(".organonignore build error: {e:?}");
                None
            }
        }
    }

    pub fn is_ignored(&self, path: &Path) -> bool {
        // Layer 1: built-in segments
        if path.components().any(|c| {
            let s = c.as_os_str().to_string_lossy();
            is_builtin_ignored(&s)
        }) {
            return true;
        }

        // Layer 2: extra segments from config
        if !self.extra_segments.is_empty()
            && path.components().any(|c| {
                let s = c.as_os_str().to_string_lossy();
                self.extra_segments.iter().any(|seg| seg == s.as_ref())
            })
        {
            return true;
        }

        // Layer 3: .organonignore gitignore rules. A file inside an ignored
        // directory (`logs/`) is ignored too, as in git and as the
        // reconcile walk (which prunes ignored directories) already treats
        // it. Only paths under the root may be matched against parents: the
        // ignore crate panics otherwise.
        if let Some(gi) = &self.gitignore {
            let is_dir = path.is_dir();
            let matched = if path.starts_with(gi.path()) {
                gi.matched_path_or_any_parents(path, is_dir)
            } else {
                gi.matched(path, is_dir)
            };
            if matched.is_ignore() {
                return true;
            }
        }

        false
    }
}

/// Convenience function for callers that don't have an IgnoreSet (e.g. tests).
pub fn is_ignored_default(path: &Path) -> bool {
    path.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        is_builtin_ignored(&s)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_temp_files_are_ignored() {
        let rules = IgnoreSet::load(Path::new("/tmp/work"), &[]);
        assert!(rules.is_ignored(Path::new("/tmp/work/notes/.plan.md.organon-sync")));
        assert!(!rules.is_ignored(Path::new("/tmp/work/notes/plan.md")));
        assert!(!rules.is_ignored(Path::new("/tmp/work/notes/plan.md.conflict-1700000000")));
    }

    #[test]
    fn files_inside_ignored_directories_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join(".organonignore"), "logs/\ngenerated\n*.tmp\n").unwrap();
        std::fs::create_dir_all(root.join("logs/2026")).unwrap();
        std::fs::create_dir_all(root.join("src/generated")).unwrap();
        let rules = IgnoreSet::load(&root, &[]);
        assert!(rules.is_ignored(&root.join("logs/2026/a.log")));
        assert!(rules.is_ignored(&root.join("src/generated/api.rs")));
        assert!(rules.is_ignored(&root.join("src/x.tmp")));
        assert!(!rules.is_ignored(&root.join("src/main.rs")));
        assert!(!rules.is_ignored(&root.join("logs.md")));
        // Outside the root: no panic, no parent matching.
        assert!(!rules.is_ignored(Path::new("/elsewhere/logs/a.log")));
    }

    #[test]
    fn ignores_swift_build_and_python_package_metadata() {
        let rules = IgnoreSet::load(Path::new("/tmp/work"), &[]);
        for path in [
            "/tmp/work/HomelabKit/.build/debug/Model.d",
            "/tmp/work/HomelabKit/.swiftpm/configuration/registries.json",
            "/tmp/work/src/lacon.egg-info/PKG-INFO",
        ] {
            assert!(rules.is_ignored(Path::new(path)));
            assert!(is_ignored_default(Path::new(path)));
        }
        assert!(!rules.is_ignored(Path::new("/tmp/work/src/models.py")));
    }
}

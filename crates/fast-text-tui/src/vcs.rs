//! Version-control state for the UI, backed by `fast-text-vcs`.
//!
//! The provider abstraction lives in its own crate (`fast-text-vcs`); this
//! module only caches what the status bar and explorer need: the head label,
//! the working-copy status and per-line gutter marks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use fast_text_vcs::{FileStatus, VcsProvider};

pub use fast_text_vcs::marks_from_diff;
pub use fast_text_vcs::LineMark as VcsMark;

/// Cached repository state for the current workspace.
#[derive(Default)]
pub struct VcsInfo {
    pub provider: Option<Box<dyn VcsProvider>>,
    /// Branch, bookmark or change label.
    pub head: Option<String>,
    /// Working-copy status keyed by path relative to the repository root.
    pub status: HashMap<PathBuf, FileStatus>,
}

impl std::fmt::Debug for VcsInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VcsInfo")
            .field("provider", &self.provider.as_ref().map(|p| p.name()))
            .field("head", &self.head)
            .field("status", &self.status)
            .finish()
    }
}

impl VcsInfo {
    /// Re-detects the provider for `root` and refreshes its state.
    pub fn detect(&mut self, root: &Path) {
        self.provider = fast_text_vcs::detect(root);
        self.refresh();
    }

    /// Re-reads the head label and working-copy status.
    pub fn refresh(&mut self) {
        let Some(provider) = self.provider.as_deref() else {
            self.head = None;
            self.status.clear();
            return;
        };
        self.head = provider.head_label().ok();
        self.status = provider
            .status()
            .map(|entries| entries.into_iter().collect())
            .unwrap_or_default();
    }

    /// The provider's name (`git` / `jj`), when one was detected.
    pub fn name(&self) -> Option<&'static str> {
        self.provider.as_deref().map(|p| p.name())
    }

    /// The status of an absolute path, if it changed.
    pub fn status_for(&self, path: &Path) -> Option<FileStatus> {
        let provider = self.provider.as_deref()?;
        // The explorer draws this for every row on every frame, so avoid the
        // canonicalize() syscall that `relative` makes when the path already
        // starts with the provider's root.
        let rel = path
            .strip_prefix(provider.root())
            .ok()
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .filter(|rel| !rel.is_empty())
            .or_else(|| provider.relative(path).ok())?;
        self.status.get(&PathBuf::from(rel)).copied()
    }

    /// `(added, modified, deleted)` counts for the status bar.
    pub fn counts(&self) -> (usize, usize, usize) {
        let mut added = 0;
        let mut modified = 0;
        let mut deleted = 0;
        for status in self.status.values() {
            match status {
                FileStatus::Added | FileStatus::Untracked => added += 1,
                FileStatus::Deleted => deleted += 1,
                _ => modified += 1,
            }
        }
        (added, modified, deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeProvider {
        root: PathBuf,
    }

    impl VcsProvider for FakeProvider {
        fn name(&self) -> &'static str {
            "git"
        }
        fn root(&self) -> &Path {
            &self.root
        }
        fn head_label(&self) -> Result<String, String> {
            Ok("main".into())
        }
        fn status(&self) -> Result<Vec<(PathBuf, FileStatus)>, String> {
            Ok(vec![(PathBuf::from("a.rs"), FileStatus::Modified)])
        }
        fn file_base_content(&self, _path: &Path) -> Result<String, String> {
            Ok(String::new())
        }
        fn log(&self, _limit: usize) -> Result<Vec<fast_text_vcs::CommitSummary>, String> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn status_lookup_uses_the_provider_relative_path() {
        let dir = std::env::temp_dir().join(format!("ft-vcs-info-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.rs");
        std::fs::write(&file, "").unwrap();

        let mut info = VcsInfo {
            provider: Some(Box::new(FakeProvider { root: dir.clone() })),
            ..Default::default()
        };
        info.status
            .insert(PathBuf::from("a.rs"), FileStatus::Modified);
        assert_eq!(info.name(), Some("git"));
        assert_eq!(info.status_for(&file), Some(FileStatus::Modified));
        assert_eq!(info.counts(), (0, 1, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counts_group_statuses() {
        let mut info = VcsInfo::default();
        info.status
            .insert(PathBuf::from("a.rs"), FileStatus::Modified);
        info.status.insert(PathBuf::from("b.rs"), FileStatus::Added);
        info.status
            .insert(PathBuf::from("c.rs"), FileStatus::Untracked);
        info.status
            .insert(PathBuf::from("d.rs"), FileStatus::Deleted);
        assert_eq!(info.counts(), (2, 1, 1));
        assert_eq!(info.name(), None);
        assert_eq!(info.status_for(Path::new("/anywhere")), None);
    }
}

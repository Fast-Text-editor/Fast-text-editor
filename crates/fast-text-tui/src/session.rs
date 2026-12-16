//! Per-workspace session persistence: tabs, pane layout, cursors and scroll.
//!
//! The session is written atomically to `session.json` beside the user config
//! when the editor exits, and restored at startup when `ft` is launched with no
//! explicit files. It intentionally stores only view/workspace state; the
//! buffers themselves still come from disk, with untitled buffers kept inline
//! up to a small cap so a lost terminal does not discard a scratch buffer.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::app::{PaneLayout, SplitDirection};

/// Bumped when the on-disk shape changes incompatibly.
pub const VERSION: u32 = 1;
/// Untitled buffers larger than this are not persisted (they are usually logs).
pub const MAX_INLINE_BYTES: usize = 1024 * 1024;

/// The whole restorable session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Session {
    pub version: u32,
    /// The explorer root, when one was open.
    pub root: Option<PathBuf>,
    pub active: usize,
    pub panes: PaneNode,
    pub editors: Vec<EditorSession>,
}

/// A serializable mirror of [`PaneLayout`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind")]
pub enum PaneNode {
    Empty,
    Leaf {
        index: usize,
    },
    Split {
        direction: Direction,
        first: Box<PaneNode>,
        second: Box<PaneNode>,
        ratio: f64,
    },
}

/// A serializable mirror of [`SplitDirection`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Horizontal,
    Vertical,
}

/// One editor's restorable view state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EditorSession {
    /// The backing file, or `None` for an untitled buffer.
    pub path: Option<PathBuf>,
    /// Inline text for untitled buffers (bounded by [`MAX_INLINE_BYTES`]).
    pub untitled_text: Option<String>,
    pub cursor: usize,
    pub scroll_line: usize,
    pub scroll_col: usize,
    /// Collapsed indentation ranges, so folders reopen as they were left.
    #[serde(default)]
    pub folded: Vec<(usize, usize)>,
}

impl PaneNode {
    /// Converts a live pane tree into its serializable form.
    pub fn from_layout(layout: &PaneLayout) -> Self {
        match layout {
            PaneLayout::Empty => Self::Empty,
            PaneLayout::Leaf(index) => Self::Leaf { index: *index },
            PaneLayout::Split {
                direction,
                first,
                second,
                ratio,
            } => Self::Split {
                direction: match direction {
                    SplitDirection::Horizontal => Direction::Horizontal,
                    SplitDirection::Vertical => Direction::Vertical,
                },
                first: Box::new(Self::from_layout(first)),
                second: Box::new(Self::from_layout(second)),
                ratio: *ratio,
            },
        }
    }

    /// Rebuilds a live pane tree, or `None` when it is empty.
    pub fn to_layout(&self) -> Option<PaneLayout> {
        match self {
            Self::Empty => None,
            Self::Leaf { index } => Some(PaneLayout::Leaf(*index)),
            Self::Split {
                direction,
                first,
                second,
                ratio,
            } => Some(PaneLayout::Split {
                direction: match direction {
                    Direction::Horizontal => SplitDirection::Horizontal,
                    Direction::Vertical => SplitDirection::Vertical,
                },
                first: Box::new(first.to_layout()?),
                second: Box::new(second.to_layout()?),
                ratio: ratio.clamp(0.1, 0.9),
            }),
        }
    }

    /// All editor indices referenced by this tree, in reading order.
    pub fn leaves(&self) -> Vec<usize> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves(&self, out: &mut Vec<usize>) {
        match self {
            Self::Leaf { index } => out.push(*index),
            Self::Split { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
            Self::Empty => {}
        }
    }
}

/// Where the session file lives: beside `config.toml`.
pub fn path() -> Option<PathBuf> {
    crate::config::Config::path()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .map(|d| d.join("session.json"))
}

/// Loads and validates a session, returning `None` for missing/incompatible files.
pub fn load(path: &Path) -> Option<Session> {
    let text = fs::read_to_string(path).ok()?;
    let session: Session = serde_json::from_str(&text).ok()?;
    if session.version != VERSION {
        return None;
    }
    Some(session)
}

/// Writes the session atomically (temp file + rename).
pub fn save(path: &Path, session: &Session) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec_pretty(session)?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&json)?;
        file.sync_all()?;
    }
    replace_file(&tmp, path)
}

/// Renames `tmp` over `path`, tolerating platforms (Windows) where a rename
/// cannot replace an existing file.
pub(crate) fn replace_file(tmp: &Path, path: &Path) -> std::io::Result<()> {
    match fs::rename(tmp, path) {
        Ok(()) => Ok(()),
        Err(first) => {
            if path.exists() {
                fs::remove_file(path)?;
                fs::rename(tmp, path)
            } else {
                Err(first)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("ft-session-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample() -> Session {
        Session {
            version: VERSION,
            root: Some(PathBuf::from("/work")),
            active: 1,
            panes: PaneNode::Split {
                direction: Direction::Horizontal,
                first: Box::new(PaneNode::Leaf { index: 0 }),
                second: Box::new(PaneNode::Leaf { index: 1 }),
                ratio: 0.4,
            },
            editors: vec![
                EditorSession {
                    path: Some(PathBuf::from("/work/a.rs")),
                    untitled_text: None,
                    cursor: 12,
                    scroll_line: 3,
                    scroll_col: 0,
                    folded: vec![(2, 5)],
                },
                EditorSession {
                    path: None,
                    untitled_text: Some("scratch".into()),
                    cursor: 7,
                    scroll_line: 0,
                    scroll_col: 0,
                    folded: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = TempDir::new();
        let path = dir.path().join("session.json");
        let session = sample();
        save(&path, &session).unwrap();
        assert_eq!(load(&path), Some(session));
    }

    #[test]
    fn rejects_an_unknown_version() {
        let dir = TempDir::new();
        let path = dir.path().join("session.json");
        let mut session = sample();
        session.version = VERSION + 1;
        save(&path, &session).unwrap();
        assert!(load(&path).is_none());
    }

    #[test]
    fn pane_nodes_round_trip_and_clamp_ratio() {
        let layout = PaneLayout::Split {
            direction: SplitDirection::Vertical,
            first: Box::new(PaneLayout::Leaf(0)),
            second: Box::new(PaneLayout::Leaf(1)),
            ratio: 0.5,
        };
        let node = PaneNode::from_layout(&layout);
        assert_eq!(node.leaves(), vec![0, 1]);
        let back = node.to_layout().unwrap();
        assert_eq!(PaneNode::from_layout(&back), node);

        let wide = PaneNode::Split {
            direction: Direction::Horizontal,
            first: Box::new(PaneNode::Leaf { index: 0 }),
            second: Box::new(PaneNode::Leaf { index: 1 }),
            ratio: 4.0,
        };
        match wide.to_layout().unwrap() {
            PaneLayout::Split { ratio, .. } => assert_eq!(ratio, 0.9),
            _ => panic!("expected a split"),
        }
    }

    #[test]
    fn empty_nodes_have_no_layout() {
        assert!(PaneNode::Empty.to_layout().is_none());
    }
}

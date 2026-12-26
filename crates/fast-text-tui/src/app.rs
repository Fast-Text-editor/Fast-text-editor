use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use fast_text_core::fuzzy::FileFinder;
use fast_text_core::{Document, Position, SearchDirection};
use fast_text_lsp::{Diagnostic, LspRange, Severity, TextEdit, WorkspaceEdit};
use fast_text_plugin::{
    Capability, CursorStyle, EditorAction, EditorContext, KeyName, KeySpec, PluginHost,
};
use fast_text_syntax::{highlight_line, HighlightSpan, LanguageId, LineState};
use fast_text_textwrite::ScriptHost;
use fast_text_update::Release;
use fast_text_vcs::VcsProvider;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::Color;
use serde_json::{json, Value};
use unicode_width::UnicodeWidthChar;

use crate::config::Config;
use crate::debug::{DebugSession, DebugUi, DebugUpdate, Phase, Section};
use crate::find_in_files;
use crate::lsp::{InstallHint, LspManager};
use crate::opencode::{DiagnosticLine, Task};
use crate::picker::{Picker, PickerItem, PickerOutcome};
use crate::plugin_manager::{ManagerAction, PluginManager};
use crate::sidebar::{Sidebar, SidebarAction};
use crate::terminal::{key_bytes, ShellSession};
use crate::theme::{normalize_name, Theme};
use crate::vcs::VcsMark;

/// A single open buffer plus its view state (scroll, highlight cache).
pub struct Editor {
    pub doc: Document,
    pub language: LanguageId,
    /// First visible line (0-based).
    pub scroll_line: usize,
    /// First visible column (in terminal cells).
    pub scroll_col: usize,
    /// True while the mouse wheel has scrolled the view away from the caret;
    /// the next key press snaps the caret back into view.
    pub free_scroll: bool,
    /// `states[i]` is the highlight state at the start of line `i`.
    states: Vec<LineState>,
    /// Buffer revision the cache was built for.
    cached_rev: u64,
    /// Collapsed indentation ranges. Each `(start, end)` hides the lines
    /// `start + 1 ..= end` while keeping `start` (the fold header) visible.
    pub(crate) folded: Vec<(usize, usize)>,
    /// Committed baseline for gutter marks; `None` until loaded.
    vcs_base: Option<String>,
    /// True once the baseline was loaded (or found unavailable).
    vcs_base_loaded: bool,
    /// Buffer revision the gutter marks were computed for.
    vcs_revision: u64,
    /// Gutter marks by 0-based line.
    vcs_marks: HashMap<usize, VcsMark>,
    /// Changed blocks derived from the same baseline.
    vcs_hunks: Vec<fast_text_vcs::HunkRange>,
}

impl Editor {
    pub fn new(doc: Document, language: LanguageId) -> Self {
        Self {
            doc,
            language,
            scroll_line: 0,
            scroll_col: 0,
            free_scroll: false,
            states: vec![LineState::default()],
            cached_rev: u64::MAX,
            folded: Vec::new(),
            vcs_base: None,
            vcs_base_loaded: false,
            vcs_revision: u64::MAX,
            vcs_marks: HashMap::new(),
            vcs_hunks: Vec::new(),
        }
    }

    pub fn from_text(text: &str, language: LanguageId) -> Self {
        Self::new(Document::from_str(text), language)
    }

    pub fn open(path: PathBuf) -> std::io::Result<Self> {
        let doc = Document::from_file(&path).map_err(|e| std::io::Error::other(e.to_string()))?;
        let language = LanguageId::from_path(&path.to_string_lossy());
        // Restore the undo stack saved when this buffer was last closed, so a
        // terminal window that disappears does not take the history with it.
        let doc = match fast_text_core::undo::load(&path) {
            Some(mut restored) => {
                if restored.text() != doc.text() {
                    restored.mark_dirty();
                }
                restored
            }
            None => doc,
        };
        Ok(Self::new(doc, language))
    }

    /// Opens `path`, or — when the file does not exist yet — creates an empty
    /// buffer bound to it with the language inferred from its name. This is how
    /// `ft newfile.py` behaves (and `Ctrl+O` on a not-yet-created file), rather
    /// than falling back to the Rust welcome buffer.
    pub fn open_or_new(path: PathBuf) -> std::io::Result<Self> {
        if path.exists() {
            return Self::open(path);
        }
        let mut doc = Document::new();
        doc.set_path(path.clone());
        let language = LanguageId::from_path(&path.to_string_lossy());
        Ok(Self::new(doc, language))
    }

    /// Invalidate the highlight cache if the buffer changed.
    fn sync_cache(&mut self) {
        let rev = self.doc.buffer().revision();
        if rev != self.cached_rev {
            self.states.truncate(1);
            self.cached_rev = rev;
            // Edits can move or delete folded regions; drop any that no longer
            // point at real lines rather than risking an out-of-range render.
            let n = self.doc.buffer().len_lines();
            self.folded
                .retain(|(start, end)| *start < n && *end < n && end > start);
        }
    }

    // --- VCS gutter marks --------------------------------------------------

    /// Drops the cached baseline so the next refresh re-reads it (after a
    /// repository refresh or a save).
    pub fn clear_vcs_base(&mut self) {
        self.vcs_base = None;
        self.vcs_base_loaded = false;
        self.vcs_revision = u64::MAX;
        self.vcs_marks.clear();
        self.vcs_hunks.clear();
    }

    /// Loads the committed baseline once per file.
    pub fn ensure_vcs_base(&mut self, provider: Option<&dyn VcsProvider>) {
        if self.vcs_base_loaded {
            return;
        }
        let Some(provider) = provider else {
            return;
        };
        let Some(path) = self.doc.path() else {
            self.vcs_base_loaded = true;
            return;
        };
        // Outside the repository there is nothing to compare against.
        if provider.relative(path).is_err() {
            self.vcs_base_loaded = true;
            return;
        }
        // An untracked file has no committed content: everything is added.
        self.vcs_base = Some(provider.file_base_content(path).unwrap_or_default());
        self.vcs_base_loaded = true;
        self.vcs_revision = u64::MAX;
    }

    /// Recomputes gutter marks when the buffer changed. The diff runs in
    /// memory against the cached baseline, never against the filesystem.
    pub fn refresh_vcs_marks(&mut self) {
        let rev = self.doc.buffer().revision();
        if rev == self.vcs_revision {
            return;
        }
        self.vcs_revision = rev;
        let Some(base) = self.vcs_base.as_deref() else {
            self.vcs_marks.clear();
            self.vcs_hunks.clear();
            return;
        };
        // Keep the per-keystroke cost bounded on very large buffers.
        if self.doc.buffer().len_lines() > 20_000 {
            self.vcs_marks.clear();
            self.vcs_hunks.clear();
            return;
        }
        let current = self.doc.text();
        self.vcs_marks = crate::vcs::marks_from_diff(base, &current);
        self.vcs_hunks = fast_text_vcs::hunks(base, &current);
    }

    /// The gutter mark for a 0-based line.
    pub fn vcs_mark(&self, line: usize) -> Option<VcsMark> {
        self.vcs_marks.get(&line).copied()
    }

    /// The changed blocks relative to the committed baseline.
    pub fn vcs_hunks(&self) -> &[fast_text_vcs::HunkRange] {
        &self.vcs_hunks
    }

    /// Reverts the hunk at `line` to the committed baseline, as one undo step.
    pub fn revert_hunk_at(&mut self, line: usize) -> Option<fast_text_vcs::HunkRange> {
        let hunk = self.vcs_hunks.iter().copied().find(|h| h.contains(line))?;
        let base = self.vcs_base.as_deref()?;
        let base_lines: Vec<&str> = base.lines().collect();
        let last_line = self.doc.buffer().len_lines().saturating_sub(1);
        let start_line = hunk.start.min(last_line);
        let end_line = hunk.end.min(self.doc.buffer().len_lines());
        let start = self.doc.index_of(Position::new(start_line, 0));
        let end = if end_line > last_line {
            self.doc.buffer().len_chars()
        } else {
            self.doc.index_of(Position::new(end_line, 0))
        };
        let slice = base_lines
            .get(hunk.base_start..hunk.base_end.min(base_lines.len()))
            .unwrap_or(&[]);
        let text: String = slice.iter().map(|line| format!("{line}\n")).collect();
        if text.is_empty() {
            self.doc.delete_range(start, end);
        } else {
            self.doc.select(start, end);
            self.doc.insert_str(&text);
        }
        self.vcs_revision = u64::MAX;
        Some(hunk)
    }

    /// Leading whitespace width (tabs count as one column) for fold detection.
    fn indent_of(line: &str) -> usize {
        line.chars().take_while(|c| *c == ' ' || *c == '\t').count()
    }

    /// Whether `line` is the header of an active fold.
    pub fn is_fold_start(&self, line: usize) -> bool {
        self.folded.iter().any(|(start, _)| *start == line)
    }

    /// Whether `line` is hidden inside some fold.
    pub fn is_hidden(&self, line: usize) -> bool {
        self.folded
            .iter()
            .any(|(start, end)| line > *start && line <= *end)
    }

    /// The fold hiding `line`, if any.
    pub fn fold_containing(&self, line: usize) -> Option<(usize, usize)> {
        self.folded
            .iter()
            .copied()
            .find(|(start, end)| line > *start && line <= *end)
    }

    /// The next visible line at or after `line` (or the line count when past
    /// the end).
    pub fn next_visible_line(&self, line: usize) -> usize {
        let n = self.doc.buffer().len_lines();
        let mut line = line;
        while line < n && self.is_hidden(line) {
            line += 1;
        }
        line
    }

    /// Number of visible lines in `[from, to)` (`to` exclusive). Folds are few,
    /// so walking line by line stays cheap even with large hidden blocks.
    pub fn visible_lines_between(&self, from: usize, to: usize) -> usize {
        let mut count = 0;
        let mut line = self.next_visible_line(from);
        while line < to {
            count += 1;
            line = self.next_visible_line(line + 1);
        }
        count
    }

    /// The topmost line that keeps `target` on the last of `rows` visible rows.
    pub fn scroll_top_for(&self, target: usize, rows: usize) -> usize {
        let mut top = target;
        let mut count = 1;
        while top > 0 && count < rows {
            top -= 1;
            if !self.is_hidden(top) {
                count += 1;
            }
        }
        self.next_visible_line(top)
    }

    /// Whether `line` begins an indented block that can be folded.
    pub fn is_foldable(&self, line: usize) -> bool {
        let n = self.doc.buffer().len_lines();
        let base = Self::indent_of(&self.doc.buffer().line_str(line));
        let mut l = line + 1;
        // Bounded so a per-frame indicator on every visible row stays cheap.
        let limit = (line + 512).min(n);
        while l < limit {
            let text = self.doc.buffer().line_str(l);
            if text.trim().is_empty() {
                l += 1;
                continue;
            }
            return Self::indent_of(&text) > base;
        }
        false
    }

    /// The indentation range that `line` would fold, if it has one.
    pub fn fold_range_at(&self, line: usize) -> Option<(usize, usize)> {
        let n = self.doc.buffer().len_lines();
        if line + 1 >= n {
            return None;
        }
        let base = Self::indent_of(&self.doc.buffer().line_str(line));
        let mut end = line;
        let mut l = line + 1;
        while l < n {
            let text = self.doc.buffer().line_str(l);
            if text.trim().is_empty() {
                l += 1;
                continue;
            }
            if Self::indent_of(&text) <= base {
                break;
            }
            end = l;
            l += 1;
        }
        (end > line).then_some((line, end))
    }

    /// Collapses the block at the caret, or expands it when already folded.
    pub fn toggle_fold(&mut self) {
        let line = self.doc.cursor_position().line;
        if self.is_fold_start(line) {
            self.folded.retain(|(start, _)| *start != line);
            return;
        }
        if let Some(range) = self.fold_range_at(line) {
            self.folded.push(range);
            self.folded.sort_unstable();
        }
    }

    /// Folds every top-level indented block.
    pub fn fold_all(&mut self) {
        self.folded.clear();
        let n = self.doc.buffer().len_lines();
        let mut line = 0;
        while line < n {
            if let Some((start, end)) = self.fold_range_at(line) {
                self.folded.push((start, end));
                line = end + 1;
            } else {
                line += 1;
            }
        }
        self.clamp_cursor_to_visible();
    }

    /// Expands every fold.
    pub fn unfold_all(&mut self) {
        self.folded.clear();
    }

    /// Replaces the fold set from a saved session, dropping invalid ranges.
    pub fn restore_folds(&mut self, folds: Vec<(usize, usize)>) {
        let n = self.doc.buffer().len_lines();
        self.folded = folds
            .into_iter()
            .filter(|(start, end)| *start < n && *end < n && end > start)
            .collect();
        self.clamp_cursor_to_visible();
    }

    /// Moves the caret out of a hidden region to the fold header.
    pub fn clamp_cursor_to_visible(&mut self) {
        let line = self.doc.cursor_position().line;
        if let Some((start, _)) = self.fold_containing(line) {
            let at = self.doc.index_of(Position::new(start, 0));
            self.doc.set_cursor(at);
        }
    }

    const HIGHLIGHT_LOOKAHEAD: usize = 400;

    /// True once highlight state for `line` is available.
    pub fn highlight_ready(&self, line: usize) -> bool {
        line < self.states.len()
    }

    /// Advance the highlight state toward `target`, computing at most `budget`
    /// lines per call. Returns how many lines were processed.
    pub fn step_highlight_to(&mut self, target: usize, budget: usize) -> usize {
        self.sync_cache();
        let lang = self.language.language();
        let n_lines = self.doc.buffer().len_lines();
        if n_lines == 0 {
            return 0;
        }
        let target = target.min(n_lines.saturating_sub(1));
        let mut stepped = 0usize;
        while stepped < budget && self.states.len() <= target {
            let i = self.states.len().saturating_sub(1);
            if i >= n_lines {
                break;
            }
            let mut state = self.states[i].clone();
            let text = self.doc.buffer().line_str(i);
            highlight_line(&lang, &text, &mut state);
            self.states.push(state);
            stepped += 1;
        }
        stepped
    }

    /// Ensures highlight state is computed up to (and including) `line`, with a small
    /// lookahead cap per call to avoid stalling on very large files.
    fn ensure_states(&mut self, line: usize) {
        self.sync_cache();
        let lang = self.language.language();
        let n_lines = self.doc.buffer().len_lines();
        let target = line.min(n_lines.saturating_sub(1));
        let cap = (self.states.len().saturating_sub(1) + Self::HIGHLIGHT_LOOKAHEAD).min(target);
        while self.states.len() <= cap {
            let i = self.states.len().saturating_sub(1);
            if i >= n_lines {
                break;
            }
            let mut state = self.states[i].clone();
            let text = self.doc.buffer().line_str(i);
            highlight_line(&lang, &text, &mut state);
            self.states.push(state);
        }
    }

    /// Returns highlight spans for a single line. Lines whose state has not been
    /// computed yet render unhighlighted rather than with a wrong carried state.
    pub fn highlights(&mut self, line: usize) -> Vec<HighlightSpan> {
        self.ensure_states(line);
        if !self.highlight_ready(line) {
            return Vec::new();
        }
        let mut state = self.states[line].clone();
        let lang = self.language.language();
        let text = self.doc.buffer().line_str(line);
        highlight_line(&lang, &text, &mut state)
    }

    /// Switch languages, invalidating the highlight cache.
    pub fn set_language(&mut self, language: LanguageId) {
        if self.language != language {
            self.language = language;
            self.states.truncate(1);
            self.cached_rev = u64::MAX;
        }
    }

    pub fn title(&self) -> String {
        match self.doc.path() {
            Some(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.to_string_lossy().into_owned()),
            None => "untitled".to_string(),
        }
    }

    pub fn is_untitled(&self) -> bool {
        self.doc.path().is_none()
    }
}

/// The active minibuffer prompt, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prompt {
    None,
    OpenFile {
        input: String,
    },
    SaveAs {
        input: String,
    },
    Find {
        input: String,
    },
    Replace {
        find: String,
        replace: String,
        on_replace: bool,
    },
    GotoLine {
        input: String,
    },
    Language {
        input: String,
        selected: usize,
    },
    Command {
        input: String,
    },
    /// A `TextWrite: ` prompt that runs an automation file.
    Automation {
        input: String,
    },
    /// A project-wide literal search.
    FindInFiles {
        input: String,
    },
    /// New name for the symbol under the cursor (LSP rename).
    Rename {
        input: String,
    },
    /// Name to store the last recorded macro under.
    SaveMacro {
        input: String,
    },
    /// Evaluates a TextWrite snippet against the active buffer.
    Eval {
        input: String,
    },
    /// A debugger watch expression.
    Watch {
        input: String,
    },
    /// Workspace-wide symbol search.
    WorkspaceSymbols {
        input: String,
    },
    /// Message for a version-control commit.
    CommitMessage {
        input: String,
    },
    /// The `:` command bar (`:w`, `:q`, `:theme …`, or a TextWrite expression).
    CommandLine {
        input: String,
    },
    /// Chooses the folder shown in the explorer sidebar.
    OpenFolder {
        input: String,
    },
    /// Copies a plugin file into the user plugin directory.
    InstallPlugin {
        input: String,
    },
    /// Fuzzy workspace file search (`Ctrl+Shift+C`).
    FileFinder {
        input: String,
        selected: usize,
    },
}

impl Prompt {
    pub fn is_active(&self) -> bool {
        !matches!(self, Prompt::None)
    }

    /// The label and current input shown in the minibuffer.
    pub fn render(&self) -> Option<(String, String)> {
        match self {
            Prompt::None => None,
            Prompt::OpenFile { input } => Some(("Open file: ".into(), input.clone())),
            Prompt::SaveAs { input } => Some(("Save as: ".into(), input.clone())),
            Prompt::Find { input } => Some(("Find: ".into(), input.clone())),
            Prompt::Replace {
                find,
                replace,
                on_replace,
            } => Some((
                if *on_replace {
                    "Replace with: ".into()
                } else {
                    "Replace: ".into()
                },
                if *on_replace {
                    replace.clone()
                } else {
                    find.clone()
                },
            )),
            Prompt::GotoLine { input } => Some(("Go to line: ".into(), input.clone())),
            Prompt::Language { input, .. } => Some(("Language: ".into(), input.clone())),
            Prompt::Command { input } => Some(("Command: ".into(), input.clone())),
            Prompt::Automation { input } => Some(("Run automation: ".into(), input.clone())),
            Prompt::Eval { input } => Some(("TextWrite: ".into(), input.clone())),
            Prompt::Watch { input } => Some(("Watch: ".into(), input.clone())),
            Prompt::WorkspaceSymbols { input } => {
                Some(("Workspace symbol: ".into(), input.clone()))
            }
            Prompt::CommitMessage { input } => Some(("Commit message: ".into(), input.clone())),
            Prompt::CommandLine { input } => Some((":".into(), input.clone())),
            Prompt::OpenFolder { input } => Some(("Open folder: ".into(), input.clone())),
            Prompt::FindInFiles { input } => Some(("Find in files: ".into(), input.clone())),
            Prompt::Rename { input } => Some(("Rename symbol to: ".into(), input.clone())),
            Prompt::SaveMacro { input } => Some(("Save macro as: ".into(), input.clone())),
            Prompt::InstallPlugin { input } => {
                Some(("Install plugin (path): ".into(), input.clone()))
            }
            Prompt::FileFinder { input, .. } => Some(("Open file (fuzzy): ".into(), input.clone())),
        }
    }
}

/// An open completion popup.
pub struct CompletionState {
    pub items: Vec<fast_text_lsp::CompletionItem>,
    pub selected: usize,
    /// Character index where the identifier under the cursor begins.
    pub prefix_start: usize,
}

/// Command palette entries handled directly by the editor, with no plugin.
const BUILTIN_COMMANDS: &[&str] = &[
    "Toggle sidebar",
    "Open folder…",
    "Manage plugins",
    "Install plugin…",
    "Cursor: bar",
    "Cursor: block",
    "Cursor: underline",
    "Reload config",
    "Open config file",
    "Find in files…",
    "Document symbols",
    "Rename symbol…",
    "Format document",
    "Code actions",
    "Toggle comment",
    "Duplicate line",
    "Delete line",
    "Move line up",
    "Move line down",
    "Record macro",
    "Stop recording",
    "Replay macro",
    "Save macro…",
    "Check for updates",
    "Install language server",
    "Retry language server",
    "Split pane right",
    "Split pane down",
    "Close pane",
    "Focus next pane",
    "Focus previous pane",
    "Restore default status line",
    "VCS: Refresh",
    "VCS: Status",
    "VCS: Log",
    "VCS: Next Hunk",
    "VCS: Previous Hunk",
    "VCS: Revert Hunk",
    "VCS: Commit",
    "Git: Diff file",
    "Toggle focus mode",
    "Toggle spell check",
    "Toggle fold",
    "Fold all",
    "Unfold all",
    "Run file",
    "Reload from disk",
    "OpenCode: fix selection",
    "OpenCode: fix file",
    "OpenCode: explain diagnostics",
    "OpenCode: bridge start",
    "OpenCode: bridge stop",
    "OpenCode: bridge status",
    "Problems",
    "Find references",
    "Go to implementation",
    "Workspace symbols",
    "Run tests",
    "Build project",
    "Debug: Start or Continue",
    "Debug: Stop",
    "Debug: Toggle Breakpoint",
    "Debug: Step Over",
    "Debug: Step Into",
    "Debug: Step Out",
    "Debug: Focus Panel",
];

/// The optional Vim editing layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VimMode {
    /// Vim keys are not intercepted; the editor behaves normally.
    #[default]
    Disabled,
    /// Motions and operators (`h`, `j`, `dd`, `gg`, `:` …).
    Normal,
    /// Ordinary typing; `Esc` returns to Normal.
    Insert,
    /// Character-wise selection, extended with motions.
    Visual,
    /// Line-wise selection.
    VisualLine,
}

impl VimMode {
    /// Short label for the status bar, or `""` when disabled.
    pub fn label(self) -> &'static str {
        match self {
            VimMode::Disabled => "",
            VimMode::Normal => "NORMAL",
            VimMode::Insert => "INSERT",
            VimMode::Visual => "VISUAL",
            VimMode::VisualLine => "V-LINE",
        }
    }
}

/// Vim layer state, including a one-character pending operator (`d`, `y`, `g`).
#[derive(Debug, Clone, Default)]
pub struct VimState {
    pub mode: VimMode,
    pending: Option<char>,
}

impl VimState {
    /// Starts in Normal mode (used when the config enables Vim).
    pub fn enabled() -> Self {
        Self {
            mode: VimMode::Normal,
            pending: None,
        }
    }

    /// True while Normal/Visual keys should be interpreted as motions.
    pub fn intercepts(&self) -> bool {
        matches!(
            self.mode,
            VimMode::Normal | VimMode::Visual | VimMode::VisualLine
        )
    }
}

/// Which way a pane is divided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDirection {
    /// Two panes side by side.
    Horizontal,
    /// Two panes stacked.
    Vertical,
}

/// A recursively split set of editor panes.
///
/// Leaves hold indices into [`App::editors`], so tabs and panes can refer to the
/// same buffer. Keeping the tree separate from the flat buffer list means the
/// existing tab/save/undo code is unchanged: only rendering and focus need to
/// know about the layout.
#[derive(Debug, Clone)]
pub enum PaneLayout {
    /// Nothing (only appears briefly while a pane is being removed).
    Empty,
    /// A single editor fills the area.
    Leaf(usize),
    /// Two child layouts separated by a divider.
    Split {
        direction: SplitDirection,
        first: Box<PaneLayout>,
        second: Box<PaneLayout>,
        /// Fraction of the area given to `first`, between 0.1 and 0.9.
        ratio: f64,
    },
}

impl Default for PaneLayout {
    fn default() -> Self {
        Self::Leaf(0)
    }
}

impl PaneLayout {
    /// Builds a right-leaning chain of horizontal splits from editor indices.
    pub fn horizontal_chain(indices: impl IntoIterator<Item = usize>) -> Self {
        Self::chain(indices, SplitDirection::Horizontal)
    }

    fn chain(indices: impl IntoIterator<Item = usize>, direction: SplitDirection) -> Self {
        let mut leaves = indices.into_iter();
        let Some(first) = leaves.next() else {
            return Self::Empty;
        };
        let mut layout = Self::Leaf(first);
        for index in leaves {
            layout = Self::Split {
                direction,
                first: Box::new(layout),
                second: Box::new(Self::Leaf(index)),
                ratio: 0.5,
            };
        }
        layout
    }

    /// True when this subtree holds no editors.
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// True when `index` is one of this subtree's leaves.
    pub fn contains(&self, index: usize) -> bool {
        match self {
            Self::Leaf(i) => *i == index,
            Self::Split { first, second, .. } => first.contains(index) || second.contains(index),
            Self::Empty => false,
        }
    }

    /// The first leaf in reading order, used when a pane closes.
    pub fn first_leaf(&self) -> Option<usize> {
        match self {
            Self::Leaf(i) => Some(*i),
            Self::Split { first, second, .. } => first.first_leaf().or_else(|| second.first_leaf()),
            Self::Empty => None,
        }
    }

    /// All leaves in reading order.
    pub fn leaves(&self) -> Vec<usize> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves(&self, out: &mut Vec<usize>) {
        match self {
            Self::Leaf(i) => out.push(*i),
            Self::Split { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
            Self::Empty => {}
        }
    }

    /// The leaf after `current` in reading order, wrapping around.
    pub fn next_leaf(&self, current: usize) -> Option<usize> {
        let leaves = self.leaves();
        let position = leaves.iter().position(|i| *i == current)?;
        Some(leaves[(position + 1) % leaves.len()])
    }

    /// The leaf before `current` in reading order, wrapping around.
    pub fn previous_leaf(&self, current: usize) -> Option<usize> {
        let leaves = self.leaves();
        let position = leaves.iter().position(|i| *i == current)?;
        Some(leaves[(position + leaves.len() - 1) % leaves.len()])
    }

    /// Replaces the pane showing `target` with two panes: the old editor and
    /// `new_index`. Returns true when a matching leaf was found.
    pub fn split(&mut self, target: usize, new_index: usize, direction: SplitDirection) -> bool {
        match self {
            Self::Leaf(index) if *index == target => {
                *self = Self::Split {
                    direction,
                    first: Box::new(Self::Leaf(target)),
                    second: Box::new(Self::Leaf(new_index)),
                    ratio: 0.5,
                };
                true
            }
            Self::Split { first, second, .. } => {
                first.split(target, new_index, direction)
                    || second.split(target, new_index, direction)
            }
            _ => false,
        }
    }

    /// Removes `target` from the tree, collapsing the split that held it.
    /// Returns the editor index that should receive focus afterwards.
    pub fn remove(&mut self, target: usize) -> Option<usize> {
        match self {
            Self::Leaf(index) if *index == target => {
                *self = Self::Empty;
                None
            }
            Self::Split { first, second, .. } => {
                let focus = if first.contains(target) {
                    first.remove(target).or_else(|| second.first_leaf())
                } else if second.contains(target) {
                    second.remove(target).or_else(|| first.first_leaf())
                } else {
                    None
                };
                if first.is_empty() {
                    *self = std::mem::replace(second.as_mut(), Self::Empty);
                } else if second.is_empty() {
                    *self = std::mem::replace(first.as_mut(), Self::Empty);
                }
                focus
            }
            _ => None,
        }
    }

    /// Adjusts leaf indices after the editor at `removed` was deleted.
    pub fn shift_after(&mut self, removed: usize) {
        match self {
            Self::Leaf(index) => {
                if *index > removed {
                    *index -= 1;
                }
            }
            Self::Split { first, second, .. } => {
                first.shift_after(removed);
                second.shift_after(removed);
            }
            Self::Empty => {}
        }
    }

    /// Replaces every leaf showing `old` with `new`.
    pub fn replace(&mut self, old: usize, new: usize) {
        match self {
            Self::Leaf(index) if *index == old => *index = new,
            Self::Split { first, second, .. } => {
                first.replace(old, new);
                second.replace(old, new);
            }
            Self::Leaf(_) | Self::Empty => {}
        }
    }
}

/// One rendered text area, with the screen-row → document-line map needed to
/// turn mouse events into buffer positions.
#[derive(Debug, Clone)]
pub struct EditorHit {
    pub area: Rect,
    pub editor: usize,
    pub rows: Vec<(u16, usize)>,
}

/// A place a picker row can jump to.
#[derive(Debug, Clone)]
struct JumpTarget {
    path: PathBuf,
    line: usize,
    /// Character column within the line.
    col: usize,
}

/// What the open picker's rows mean.
enum PickerAction {
    /// Nothing to do on accept (or an overlay without an action).
    None,
    /// Each row is a location to jump to.
    Locations(Vec<JumpTarget>),
    /// Each row is a workspace edit to apply.
    Edits(Vec<WorkspaceEdit>),
}

/// Which flavour of picker is open, when the distinction matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerKind {
    Generic,
    FindInFiles,
}

/// What the self-update dialog is currently showing.
#[derive(Debug, Clone, PartialEq)]
pub enum UpdateState {
    /// Nothing to show.
    Idle,
    /// A release check is running in the background.
    Checking,
    /// A newer release exists; the dialog asks whether to install it.
    Available {
        /// The release tag, e.g. `v0.2.0`.
        tag: String,
    },
    /// The archive is being downloaded and unpacked.
    Installing {
        /// The release tag being installed.
        tag: String,
        /// Short progress text for the dialog.
        message: String,
        /// Completion fraction for the dialog progress bar.
        fraction: Option<f32>,
    },
    /// Installed; the dialog offers a restart.
    ReadyToRestart {
        /// The release tag that is now on disk.
        tag: String,
    },
    /// The last check or install failed; the dialog shows why.
    Failed {
        /// The release involved, when there was one.
        tag: Option<String>,
        /// What went wrong.
        error: String,
    },
}

impl UpdateState {
    /// True while the dialog should capture keys and clicks.
    pub fn is_dialog_open(&self) -> bool {
        !matches!(self, UpdateState::Idle)
    }
}

/// A clickable button inside the update dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateButton {
    /// Install the offered release now.
    Yes,
    /// Install the offered release later.
    No,
    /// Restart into the freshly installed release.
    Restart,
    /// Keep running this session; restart by hand.
    Later,
    /// Dismiss a failure notice.
    Close,
}

/// Messages sent back by the update worker threads.
enum UpdateEvent {
    /// The result of a release check.
    Checked {
        /// True when the user asked for this check by hand.
        manual: bool,
        /// The newest release, or the reason there is none.
        result: Result<Option<Release>, String>,
    },
    /// A short progress note while installing.
    Progress {
        message: String,
        fraction: Option<f32>,
    },
    /// The install finished (or did not).
    Installed {
        /// The release tag that was being installed.
        tag: String,
        /// The executables replaced, or the reason there are none.
        result: Result<Vec<String>, String>,
    },
}

/// The optional "install a language server?" consent dialog.
///
/// Missing servers are detected during [`App::tick`]. We only know the command
/// to run, never run it implicitly: the user has to say yes. Keeping the state
/// here (rather than in `LspManager`) makes it easy to test without spawning a
/// package manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LspInstallState {
    /// Nothing to show.
    Idle,
    /// Asking whether to run the install command.
    Offer {
        /// Everything we know about the missing server.
        hint: InstallHint,
    },
    /// The installer is running in the background.
    Installing {
        /// The language whose server is being installed.
        language: fast_text_syntax::LanguageId,
        /// The executable we wait for.
        program: String,
    },
    /// The installer failed; the dialog explains why.
    Failed {
        /// The language whose server failed to install.
        language: fast_text_syntax::LanguageId,
        /// What went wrong.
        error: String,
    },
}

impl LspInstallState {
    /// True while the dialog should capture keys and clicks.
    pub fn is_dialog_open(&self) -> bool {
        !matches!(self, Self::Idle)
    }
}

/// Result of a background language-server install.
enum LspInstallEvent {
    Finished {
        language: fast_text_syntax::LanguageId,
        result: Result<(), String>,
    },
}

/// A clickable region of the tab bar, recorded while it is drawn.
#[derive(Debug, Clone, Copy)]
pub struct TabHit {
    /// Index of the editor the tab represents.
    pub index: usize,
    /// The tab's label area.
    pub label: Rect,
    /// The `✕` close box.
    pub close: Rect,
}

/// Whether a cell lies inside a rectangle.
fn rect_contains(rect: Rect, column: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && column >= rect.x
        && column < rect.x + rect.width
        && row >= rect.y
        && row < rect.y + rect.height
}

/// Picks the explorer's starting folder: the directory of the first opened
/// file, or the process working directory when no file was named.
fn default_root(editors: &[Editor]) -> PathBuf {
    for editor in editors {
        if let Some(path) = editor.doc.path() {
            let dir = path
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            return canonical(dir);
        }
    }
    canonical(Path::new("."))
}

/// Resolves `path` to an absolute form when possible, otherwise keeps it as-is.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// A cheap fingerprint of a file's on-disk state: `(modified nanos, length)`.
fn disk_stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos() as u64;
    Some((modified, meta.len()))
}

/// Reads the git index (staged) version of `path` for the diff view.
///
/// Returns the old text plus an optional note. An untracked file yields an
/// empty baseline (everything shows as added); a missing repository is an
/// error so the diff popup is not opened against a meaningless baseline.
fn git_baseline(path: &Path) -> Result<(String, Option<String>), String> {
    use std::process::Command;

    // Git reports canonical paths (on macOS `/var` is really `/private/var`,
    // on Windows short names and drive-letter case differ), so resolve ours
    // the same way before asking for the relative path.
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(dir)
        .output()
        .map_err(|e| format!("git unavailable: {e}"))?;
    if !out.status.success() {
        return Err("not inside a git repository".to_string());
    }
    let root = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let rel = path
        .strip_prefix(&root)
        .map_err(|_| "file is outside the git repository".to_string())?;
    let rel = rel.to_string_lossy().replace('\\', "/");

    let tracked = Command::new("git")
        .args(["ls-files", "--error-unmatch", "--", &rel])
        .current_dir(&root)
        .output()
        .map_err(|e| format!("git unavailable: {e}"))?;
    if !tracked.status.success() {
        return Ok((String::new(), Some("new file (untracked)".to_string())));
    }

    let out = Command::new("git")
        .args(["show", &format!(":{rel}")])
        .current_dir(&root)
        .output()
        .map_err(|e| format!("git show failed: {e}"))?;
    if !out.status.success() {
        return Ok((String::new(), Some("no indexed baseline".to_string())));
    }
    Ok((String::from_utf8_lossy(&out.stdout).into_owned(), None))
}

/// The application: a set of editors, UI state, and input handling.
pub struct App {
    pub editors: Vec<Editor>,
    pub active: usize,
    pub should_quit: bool,
    pub prompt: Prompt,
    pub message: Option<String>,
    pub is_error: bool,
    /// A status-line override installed by a script with `set_status`.
    /// `None` restores the built-in status line.
    pub custom_status: Option<String>,
    pub theme: Theme,
    /// The name of the active theme, e.g. `dark` or `monokai`.
    pub theme_name: String,
    pub dark_theme: bool,
    /// Themes loaded from `~/.config/fast-text/themes/*.toml`.
    pub user_themes: Vec<Theme>,
    pub show_help: bool,
    pub clipboard: String,
    pub last_search: Option<String>,
    pub last_search_case: bool,
    /// True once a quit has been attempted with unsaved changes.
    pub force_quit_armed: bool,
    /// Buffer armed for a discard-on-close confirmation: `(index, revision)`.
    close_armed: Option<(usize, u64)>,
    /// The shape drawn for the terminal cursor.
    pub cursor_style: CursorStyle,
    /// Last known content viewport (rows, cols), updated during draw.
    pub viewport_rows: u16,
    pub viewport_cols: u16,
    /// The rectangle the text area occupied on the last draw, including the
    /// gutter. Used to turn mouse clicks into buffer positions.
    pub editor_area: Rect,
    /// Rendered text areas and their screen-row → document-line maps.
    /// Diagnostic overlay rows are intentionally absent, so clicking one does
    /// nothing.
    pub editor_hits: Vec<EditorHit>,
    /// How the open buffers are arranged into panes.
    pub panes: PaneLayout,
    /// Anchor character index while the left mouse button is dragging.
    mouse_drag: Option<usize>,
    /// Draw LSP messages under the line they belong to.
    pub inline_diagnostics: bool,
    /// Vim-style Normal/Insert/Visual layer (off by default).
    pub vim: VimState,
    /// Loaded Rhai plugins.
    pub plugins: PluginHost,
    /// Loaded TextWrite editor scripts.
    pub scripts: ScriptHost,
    /// Discovers plugins on disk and tracks which are enabled.
    pub plugin_manager: PluginManager,
    /// Enabled extensions that failed to load, surfaced in the command palette.
    pub plugin_load_failures: Vec<(PathBuf, String)>,
    /// Language server sessions.
    pub lsp: LspManager,
    /// Active completion popup, if any.
    pub completion: Option<CompletionState>,
    /// Console/terminal panel visible.
    pub console_visible: bool,
    /// Console input buffer.
    pub console_input: String,
    /// Console output lines.
    pub console_output: Vec<String>,
    /// The directory the console's shell commands run in. `cd` updates it, so
    /// the next command starts where the previous one finished.
    pub console_cwd: PathBuf,
    /// Previous console commands, oldest first.
    pub console_history: Vec<String>,
    /// The history entry Up/Down is showing, if any.
    console_history_index: Option<usize>,
    /// The half-typed command set aside while browsing history.
    console_draft: String,
    /// Live PTY shell backing the console, created lazily by the event loop.
    pub shell: Option<ShellSession>,
    /// Full editor size in cells, used to size the PTY when the panel opens.
    terminal_size: (u16, u16),
    /// How many history rows the terminal view is scrolled back.
    pub terminal_scroll: usize,
    /// Why a PTY shell could not be started, shown instead of a dead terminal.
    pub terminal_error: Option<String>,
    /// Console panel rectangle from the last draw, used by mouse scrolling.
    pub console_area: Option<Rect>,
    /// Preferred console shell on Windows (`default`, `cmd`, `powershell`, `pwsh`, or a path).
    pub console_shell_windows: String,
    /// Preferred console shell on Linux.
    pub console_shell_linux: String,
    /// Preferred console shell on macOS.
    pub console_shell_macos: String,
    /// Actions scheduled for future frames by a timed automation.
    pending: VecDeque<(Instant, EditorAction)>,
    /// Sorted names of every selectable language (curated + imported).
    language_names: Vec<&'static str>,
    /// The folder explorer shown along the left edge.
    pub sidebar: Sidebar,
    /// Clickable tab-bar regions, refreshed on every draw.
    pub tab_hits: Vec<TabHit>,
    /// Clickable Run button in the top bar, refreshed on every draw.
    pub run_hit: Rect,
    /// Cached workspace index for the fuzzy file finder.
    pub file_finder: Option<FileFinder>,
    /// When undo snapshots were last written, for the periodic autosave.
    last_persist: Instant,
    /// Last seen `(modified, len)` per open file, for external-change detection.
    disk_stamps: BTreeMap<PathBuf, (u64, u64)>,
    /// Files changed on disk while the buffer had unsaved edits.
    external_changes: BTreeSet<PathBuf>,
    /// When the filesystem was last checked for external changes.
    last_disk_check: Instant,
    /// When version-control status was last polled.
    last_vcs_refresh: Instant,
    /// True while a lifecycle hook is running, so `save()` inside
    /// `on_buffer_save` cannot recurse forever.
    in_hook: bool,
    /// `[keys]` from `config.toml`: user bindings, the highest precedence.
    pub keybindings: HashMap<KeySpec, String>,
    /// Where `config.toml` was read from (or would be written to).
    pub config_path: Option<PathBuf>,
    /// The generic list overlay (symbols, code actions, find in files).
    pub picker: Picker,
    /// Version-control head/status for the current workspace.
    pub vcs: crate::vcs::VcsInfo,
    /// The open in-editor diff popup, if any.
    pub diff: Option<crate::diff::DiffView>,
    /// The active debug session, if any.
    pub debug: Option<crate::debug::DebugSession>,
    /// Debug panel focus and selection state.
    pub debug_ui: crate::debug::DebugUi,
    /// Breakpoints per file, keyed by path (0-based lines).
    pub breakpoints: BTreeMap<PathBuf, BTreeSet<usize>>,
    /// Debug adapters from config: the built-in registry plus overrides.
    pub debug_adapters: Vec<crate::debug::AdapterConfig>,
    /// The local bridge OpenCode connects to, when started.
    pub bridge: Option<crate::bridge::BridgeHandle>,
    /// Hides nonessential panels for distraction-free writing.
    pub focus_mode: bool,
    /// Underlines typos in prose/comments.
    pub spell_check: bool,
    /// What a chosen picker row means.
    picker_action: PickerAction,
    /// Which picker flavour is open.
    picker_kind: PickerKind,
    /// The live find-in-files query.
    pub find_query: String,
    /// Whether find-in-files matches case.
    pub find_case_sensitive: bool,
    /// The most recent find-in-files results.
    find_results: Vec<find_in_files::FileMatch>,
    /// Keys recorded so far, while a macro is being recorded.
    recording: Option<Vec<KeyEvent>>,
    /// The last macro recorded or loaded, ready to replay.
    last_macro: Option<Vec<KeyEvent>>,
    /// Named macros, shown in the command palette as `Macro: <name>`.
    macros: HashMap<String, Vec<KeyEvent>>,
    /// True while a macro is replaying (so replays are not re-recorded).
    replaying: bool,
    /// The self-update dialog's state.
    pub update: UpdateState,
    /// Button rectangles of the update dialog, refreshed on every draw.
    pub update_hits: Vec<(Rect, UpdateButton)>,
    /// Whether a startup check is allowed (`check_updates`, env override).
    pub update_checks_enabled: bool,
    /// Where the record of past checks lives (next to `config.toml`).
    pub update_record_path: Option<PathBuf>,
    /// Receiver for the update worker threads.
    update_rx: Option<Receiver<UpdateEvent>>,
    /// Cloneable sender so every worker can report back.
    update_tx: Option<Sender<UpdateEvent>>,
    /// Language-server install consent/progress dialog.
    pub lsp_install: LspInstallState,
    /// Receiver for language-server installer threads.
    lsp_install_rx: Option<Receiver<LspInstallEvent>>,
    /// Cloneable sender for language-server installer threads.
    lsp_install_tx: Option<Sender<LspInstallEvent>>,
}

/// The sentinel the console's shell prints after every command so the editor
/// can learn the directory the command ended in.
const CONSOLE_CWD_SENTINEL: &str = "__fast_text_cwd__";

/// The PTY size implied by the fixed-height console panel.
fn console_ppty_size((cols, rows): (u16, u16)) -> (u16, u16) {
    (
        cols.saturating_sub(2).max(1),
        rows.saturating_sub(2).clamp(1, 8),
    )
}

/// The user's home directory, or `/` when `HOME` is unset.
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Shortens a directory for the prompt: `~`, `~/sub`, or the full path.
fn prompt_dir(cwd: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home {
        if cwd == home {
            return "~".to_string();
        }
        if let Ok(rest) = cwd.strip_prefix(home) {
            if !rest.as_os_str().is_empty() {
                return format!("~/{}", rest.display());
            }
        }
    }
    if cwd.as_os_str().is_empty() {
        "?".to_string()
    } else {
        cwd.display().to_string()
    }
}

/// The user name shown in the console prompt.
fn prompt_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "user".to_string())
}

/// The host name shown in the console prompt.
fn prompt_host() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|host| !host.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|host| host.trim().to_string())
                .filter(|host| !host.is_empty())
        })
        .unwrap_or_else(|| "localhost".to_string())
}

/// Splits captured console stdout into display lines and the working directory
/// reported by the trailing sentinel, dropping the sentinel itself.
fn split_console_output(stdout: &str) -> (Vec<String>, Option<PathBuf>) {
    let mut lines: Vec<String> = stdout.lines().map(str::to_string).collect();
    let mut cwd = None;
    if let Some(index) = lines
        .iter()
        .rposition(|line| line.starts_with(CONSOLE_CWD_SENTINEL))
    {
        let path = lines[index][CONSOLE_CWD_SENTINEL.len()..].to_string();
        if !path.is_empty() {
            cwd = Some(PathBuf::from(path));
        }
        lines.truncate(index);
        // The shell puts a newline in front of the sentinel; drop the empty
        // line it leaves so ordinary output is not followed by a blank row.
        if lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
    }
    (lines, cwd)
}

impl App {
    /// Builds an editor with the built-in defaults. `App::with_config` is the
    /// same thing with a user's `config.toml` applied on top.
    pub fn new(files: Vec<PathBuf>) -> Self {
        Self::with_config(files, Config::default())
    }

    /// Builds an editor, applying the settings and keybindings from `config`.
    pub fn with_config(files: Vec<PathBuf>, config: Config) -> Self {
        Self::with_config_and_layout(files, config, false)
    }

    /// Builds an editor, optionally arranging the files into split panes
    /// (`ft -O file1 file2`). Without `-O` every file is a tab in one pane.
    pub fn with_config_and_layout(files: Vec<PathBuf>, config: Config, split: bool) -> Self {
        // `FAST_TEXT_LSP=0` still wins, so a stray config can't force LSP on.
        let lsp = config.lsp && lsp_enabled();
        let mut app = Self::base(files, lsp, split);
        let warnings = app.apply_config(config);
        if !warnings.is_empty() {
            app.set_error(format!("fast-text: {}", warnings.join("; ")));
        }
        app.run_buffer_hooks("on_buffer_open");
        app
    }

    /// Snapshots the open tabs, pane layout, cursors and scroll positions.
    pub fn snapshot_session(&self) -> crate::session::Session {
        use crate::session::{EditorSession, PaneNode, Session};
        let editors = self
            .editors
            .iter()
            .map(|ed| {
                let path = ed.doc.path().map(|p| p.to_path_buf());
                let text = ed.doc.text();
                let untitled_text =
                    if path.is_none() && text.len() <= crate::session::MAX_INLINE_BYTES {
                        Some(text)
                    } else {
                        None
                    };
                EditorSession {
                    path,
                    untitled_text,
                    cursor: ed.doc.cursor(),
                    scroll_line: ed.scroll_line,
                    scroll_col: ed.scroll_col,
                    folded: ed.folded.clone(),
                }
            })
            .collect();
        Session {
            version: crate::session::VERSION,
            root: Some(self.sidebar.root().to_path_buf()),
            active: self.active.min(self.editors.len().saturating_sub(1)),
            panes: PaneNode::from_layout(&self.panes),
            editors,
        }
    }

    /// Writes the current session beside the config. Failures are ignored: a
    /// read-only home directory must not stop the editor from exiting.
    pub fn save_session(&self) {
        if let Some(path) = crate::session::path() {
            let _ = crate::session::save(&path, &self.snapshot_session());
        }
    }

    /// Replaces the open buffers and layout with a saved session. Returns false
    /// when the session is unusable (empty, or references missing editors).
    pub fn restore_session(&mut self, session: &crate::session::Session) -> bool {
        let Some(panes) = session.panes.to_layout() else {
            return false;
        };
        let mut editors = Vec::new();
        for saved in &session.editors {
            let editor = match &saved.path {
                Some(path) => Editor::open_or_new(path.clone()).ok(),
                None => saved
                    .untitled_text
                    .as_ref()
                    .map(|text| Editor::from_text(text, LanguageId::Plain)),
            };
            let Some(mut ed) = editor else {
                continue;
            };
            let max = ed.doc.buffer().len_chars();
            ed.doc.set_cursor(saved.cursor.min(max));
            ed.scroll_line = saved.scroll_line;
            ed.scroll_col = saved.scroll_col;
            ed.restore_folds(saved.folded.clone());
            editors.push(ed);
        }
        if editors.is_empty() || panes.leaves().iter().any(|i| *i >= editors.len()) {
            return false;
        }
        self.editors = editors;
        self.panes = panes;
        self.active = session.active.min(self.editors.len() - 1);
        if let Some(root) = &session.root {
            if root.is_dir() {
                self.sidebar.set_root(root.clone());
            }
        }
        true
    }

    /// Loads `session.json` and restores it, if present.
    pub fn restore_session_from_disk(&mut self) -> bool {
        let Some(path) = crate::session::path() else {
            return false;
        };
        let Some(session) = crate::session::load(&path) else {
            return false;
        };
        self.restore_session(&session)
    }

    fn base(files: Vec<PathBuf>, lsp: bool, split: bool) -> Self {
        let mut editors = Vec::new();
        for path in files {
            match Editor::open_or_new(path.clone()) {
                Ok(e) => editors.push(e),
                Err(err) => eprintln!("fast-text: cannot open {}: {err}", path.display()),
            }
        }
        if editors.is_empty() {
            editors.push(Editor::from_text(
                concat!(
                    "// Welcome to Fast Text\n",
                    "//\n",
                    "// Alt+H help   Ctrl+S save\n",
                    "// Ctrl+O open  Ctrl+Q quit\n",
                    "// Ctrl+F files Ctrl+P palette\n",
                    "// Ctrl+L lang  Ctrl+T theme\n",
                    "// Alt+R run    Alt+C term\n",
                    "//\n",
                    "// Ctrl+B explorer\n",
                    "// Ctrl+Shift+O folder\n",
                    "// n/N file/folder\n",
                    "// Alt+V Vim    Alt+: bar\n",
                    "// Ctrl+arrows: panes\n",
                    "// Click tab/X to open\n",
                    "//\n",
                    "// Config: config.toml\n",
                    "// Palette: Open config\n",
                    "\n",
                    "fn main() {\n",
                    "    println!(\"Hello, world!\");\n",
                    "}\n",
                ),
                LanguageId::Rust,
            ));
        }
        let count = editors.len();
        let panes = if split && count > 1 {
            PaneLayout::horizontal_chain(0..count)
        } else {
            PaneLayout::Leaf(0)
        };
        let sidebar = Sidebar::new(default_root(&editors));
        let plugin_manager = PluginManager::discover(plugin_dirs(), plugins_state_path());
        let (plugins, scripts) = plugin_manager.build_hosts();
        let plugin_load_failures = plugin_manager.load_failures();
        let user_themes = match Config::theme_dir() {
            Some(dir) => fast_text_theme::Theme::load_dir(dir)
                .0
                .into_iter()
                .map(Theme::from_shared)
                .collect(),
            None => Vec::new(),
        };
        let disk_stamps: BTreeMap<PathBuf, (u64, u64)> = editors
            .iter()
            .filter_map(|e| {
                let path = e.doc.path()?;
                Some((path.to_path_buf(), disk_stamp(path)?))
            })
            .collect();
        let mut app = Self {
            editors,
            active: 0,
            should_quit: false,
            prompt: Prompt::None,
            message: None,
            is_error: false,
            custom_status: None,
            theme: Theme::dark(),
            theme_name: "dark".to_string(),
            dark_theme: true,
            user_themes,
            show_help: false,
            clipboard: String::new(),
            last_search: None,
            last_search_case: false,
            force_quit_armed: false,
            close_armed: None,
            cursor_style: CursorStyle::Bar,
            viewport_rows: 20,
            viewport_cols: 80,
            editor_area: Rect::default(),
            editor_hits: Vec::new(),
            panes,
            mouse_drag: None,
            inline_diagnostics: true,
            vim: VimState::default(),
            plugins,
            scripts,
            plugin_manager,
            plugin_load_failures,
            lsp: LspManager::new(lsp),
            completion: None,
            console_visible: false,
            console_input: String::new(),
            console_output: Vec::new(),
            console_cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            console_history: Vec::new(),
            console_history_index: None,
            console_draft: String::new(),
            shell: None,
            terminal_size: (80, 24),
            terminal_scroll: 0,
            terminal_error: None,
            console_area: None,
            console_shell_windows: "default".to_string(),
            console_shell_linux: "default".to_string(),
            console_shell_macos: "default".to_string(),
            language_names: all_language_names(),
            pending: VecDeque::new(),
            sidebar,
            tab_hits: Vec::new(),
            run_hit: Rect::default(),
            file_finder: None,
            last_persist: Instant::now(),
            disk_stamps,
            external_changes: BTreeSet::new(),
            last_disk_check: Instant::now(),
            last_vcs_refresh: Instant::now(),
            in_hook: false,
            keybindings: HashMap::new(),
            config_path: None,
            picker: Picker::new(),
            picker_action: PickerAction::None,
            picker_kind: PickerKind::Generic,
            find_query: String::new(),
            find_case_sensitive: false,
            find_results: Vec::new(),
            vcs: crate::vcs::VcsInfo::default(),
            diff: None,
            debug: None,
            debug_ui: crate::debug::DebugUi::default(),
            breakpoints: BTreeMap::new(),
            debug_adapters: crate::debug::default_adapters(),
            bridge: None,
            focus_mode: false,
            spell_check: false,
            recording: None,
            last_macro: None,
            macros: HashMap::new(),
            replaying: false,
            update: UpdateState::Idle,
            update_hits: Vec::new(),
            update_checks_enabled: true,
            update_record_path: Config::path().map(|p| p.with_file_name("update-record")),
            update_rx: None,
            update_tx: None,
            lsp_install: LspInstallState::Idle,
            lsp_install_rx: None,
            lsp_install_tx: None,
        };
        app.detect_vcs();
        app
    }

    /// Toggles the console panel.
    pub fn toggle_console(&mut self) {
        self.console_visible = !self.console_visible;
        if self.console_visible {
            self.terminal_scroll = 0;
        }
    }

    /// Tells the app how large the editor is so the PTY can match the panel.
    ///
    /// Called by the event loop, never by tests, so no shell is spawned in a
    /// unit test.
    pub fn set_terminal_size(&mut self, cols: u16, rows: u16) {
        self.terminal_size = (cols.max(1), rows.max(1));
    }

    /// Spawns or resizes the console shell and drains its output.
    pub fn poll_terminal(&mut self) {
        if !self.console_visible {
            return;
        }
        let (cols, rows) = console_ppty_size(self.terminal_size);
        if self.shell.is_none() && self.terminal_error.is_none() {
            match ShellSession::spawn(cols, rows, &self.console_cwd, self.console_shell_pref()) {
                Ok(session) => self.shell = Some(session),
                Err(error) => {
                    self.console_output
                        .push(format!("terminal unavailable: {error}"));
                    self.terminal_error = Some(error);
                }
            }
        }
        if let Some(shell) = self.shell.as_mut() {
            shell.resize(cols, rows);
            shell.pump();
        }
    }

    /// Whether a live PTY shell is receiving keys.
    pub fn terminal_active(&self) -> bool {
        self.shell.as_ref().is_some_and(|shell| shell.alive)
    }

    /// Scrolls the console view. Negative `delta` moves back into history;
    /// positive `delta` moves towards the live end.
    pub fn scroll_terminal(&mut self, delta: isize) {
        let available = match self.shell.as_ref() {
            Some(shell) => shell.screen.scrollback_len(),
            None => self.console_output.len(),
        };
        self.terminal_scroll = if delta < 0 {
            (self.terminal_scroll as isize + delta.unsigned_abs() as isize)
                .clamp(0, available as isize) as usize
        } else {
            self.terminal_scroll.saturating_sub(delta as usize)
        };
    }

    /// How many history rows one `Ctrl+PageUp/Down` jumps.
    fn console_page_rows(&self) -> isize {
        console_ppty_size(self.terminal_size).1 as isize
    }

    /// Whether a screen cell belongs to the visible console panel.
    fn console_contains(&self, column: u16, row: u16) -> bool {
        self.console_visible
            && self
                .console_area
                .is_some_and(|area| rect_contains(area, column, row))
    }

    /// Jumps the console history to the scrollbar position under `row`.
    fn scroll_terminal_to_row(&mut self, area: Rect, row: u16) {
        let available = match self.shell.as_ref() {
            Some(shell) => shell.screen.scrollback_len(),
            None => self.console_output.len(),
        };
        if available == 0 || area.height < 3 {
            return;
        }
        let track = area.height as usize - 2;
        let offset = (row.saturating_sub(area.y + 1) as usize).min(track - 1);
        let position = ((offset * available + track / 2) / track).min(available);
        self.terminal_scroll = available - position;
    }

    /// The Kali-style first prompt line: `┌──(user㉿host)-[~/dir]`.
    pub fn console_prompt_header(&self) -> String {
        format!(
            "┌──({}㉿{})-[{}]",
            prompt_user(),
            prompt_host(),
            prompt_dir(&self.console_cwd, Some(home_dir().as_path()))
        )
    }

    /// The line the user types a command on.
    pub fn console_prompt_lead(&self) -> &'static str {
        "└─$ "
    }

    /// Executes the current console input as a shell command.
    ///
    /// Every command runs in `console_cwd`, and the shell reports the directory
    /// it ended in, so `cd` persists from one command to the next. Each command
    /// still gets a fresh shell, so variables and aliases do not.
    pub fn run_console_command(&mut self) {
        let input = self.console_input.trim().to_string();
        if input.is_empty() {
            return;
        }
        self.console_output.push(self.console_prompt_header());
        self.console_output
            .push(format!("{}{input}", self.console_prompt_lead()));
        self.remember_console_command(&input);

        if !self.console_cwd.is_dir() {
            let home = home_dir();
            self.console_output.push(format!(
                "(that directory no longer exists; running in {})",
                home.display()
            ));
            self.console_cwd = home;
        }

        // Run the command, then print the sentinel carrying the shell's final
        // working directory. A command that calls `exit` never reaches it; the
        // directory is then left unchanged.
        let script = format!(
            "{input}\n__fast_text_status=$?\nprintf '\\n{CONSOLE_CWD_SENTINEL}%s\\n' \"$PWD\"\nexit $__fast_text_status\n"
        );
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .current_dir(&self.console_cwd)
            .output();
        match output {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                let (lines, cwd) = split_console_output(&stdout);
                self.console_output.extend(lines);
                if let Some(cwd) = cwd {
                    self.console_cwd = cwd;
                }
                for line in stderr.lines() {
                    self.console_output.push(line.to_string());
                }
                if !out.status.success() {
                    self.console_output
                        .push(format!("(exit code: {})", out.status.code().unwrap_or(-1)));
                }
            }
            Err(e) => self
                .console_output
                .push(format!("error running command: {e}")),
        }
        self.console_input.clear();
        self.console_history_index = None;
        self.console_draft.clear();
        if self.console_output.len() > 1000 {
            self.console_output.drain(0..500);
        }
    }

    /// Records a command in the history, skipping an immediate repeat.
    fn remember_console_command(&mut self, input: &str) {
        if self
            .console_history
            .last()
            .is_some_and(|last| last == input)
        {
            return;
        }
        self.console_history.push(input.to_string());
        if self.console_history.len() > 200 {
            self.console_history.remove(0);
        }
    }

    /// Steps back through the command history (Up).
    fn console_history_previous(&mut self) {
        if self.console_history.is_empty() {
            return;
        }
        let index = match self.console_history_index {
            Some(0) => return,
            Some(index) => index - 1,
            None => {
                self.console_draft = std::mem::take(&mut self.console_input);
                self.console_history.len() - 1
            }
        };
        self.console_history_index = Some(index);
        self.console_input = self.console_history[index].clone();
    }

    /// Steps forward through the command history, back to the draft (Down).
    fn console_history_next(&mut self) {
        let Some(index) = self.console_history_index else {
            return;
        };
        if index + 1 < self.console_history.len() {
            self.console_history_index = Some(index + 1);
            self.console_input = self.console_history[index + 1].clone();
        } else {
            self.console_history_index = None;
            self.console_input = std::mem::take(&mut self.console_draft);
        }
    }

    /// Deletes the last word of the console input (Ctrl+W).
    fn delete_console_word(&mut self) {
        let trimmed = self.console_input.trim_end();
        let cut = trimmed
            .rfind(char::is_whitespace)
            .map(|index| index + 1)
            .unwrap_or(0);
        self.console_input.truncate(cut);
    }

    /// Handles a key press while the console panel is focused.
    pub fn handle_console_key(&mut self, key: KeyEvent) -> bool {
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.terminal_active() {
            // Alt+C and Esc belong to the editor; Ctrl+Up/Down scroll the
            // terminal's history. Everything else goes to the shell verbatim.
            match key.code {
                KeyCode::Char('c') if alt => {
                    self.console_visible = false;
                    return true;
                }
                KeyCode::Esc => {
                    self.console_visible = false;
                    return true;
                }
                KeyCode::Up if ctrl => {
                    self.scroll_terminal(-1);
                    return true;
                }
                KeyCode::Down if ctrl => {
                    self.scroll_terminal(1);
                    return true;
                }
                KeyCode::PageUp if ctrl => {
                    self.scroll_terminal(-self.console_page_rows());
                    return true;
                }
                KeyCode::PageDown if ctrl => {
                    self.scroll_terminal(self.console_page_rows());
                    return true;
                }
                _ => {}
            }
            let bytes = key_bytes(key);
            if !bytes.is_empty() {
                self.terminal_scroll = 0;
                if let Some(shell) = self.shell.as_mut() {
                    shell.write(&bytes);
                }
            }
            return true;
        }
        match key.code {
            KeyCode::Up if ctrl => {
                self.scroll_terminal(-1);
                return true;
            }
            KeyCode::Down if ctrl => {
                self.scroll_terminal(1);
                return true;
            }
            KeyCode::PageUp if ctrl => {
                self.scroll_terminal(-self.console_page_rows());
                return true;
            }
            KeyCode::PageDown if ctrl => {
                self.scroll_terminal(self.console_page_rows());
                return true;
            }
            KeyCode::Char('c') if alt => {
                self.console_visible = false;
            }
            KeyCode::Char('c') if ctrl => {
                // Like a shell: discard the half-typed line.
                self.console_input.clear();
                self.console_history_index = None;
            }
            KeyCode::Char('l') if ctrl => {
                self.console_output.clear();
            }
            KeyCode::Char('u') if ctrl => {
                self.console_input.clear();
                self.console_history_index = None;
            }
            KeyCode::Char('w') if ctrl => {
                self.delete_console_word();
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.console_input.push(c);
            }
            KeyCode::Esc => {
                self.console_visible = false;
            }
            KeyCode::Enter => {
                self.run_console_command();
            }
            KeyCode::Backspace => {
                self.console_input.pop();
            }
            KeyCode::Up => {
                self.console_history_previous();
            }
            KeyCode::Down => {
                self.console_history_next();
            }
            _ => {}
        }
        true
    }
    /// Applies a loaded config, returning the warnings it produced.
    fn apply_config(&mut self, config: Config) -> Vec<String> {
        let key_map = config.key_map();
        let mut warnings = config.warnings;
        let theme = config.theme.clone();
        self.cursor_style = config.cursor_style;
        self.inline_diagnostics = config.inline_diagnostics;
        self.vim = if config.vim {
            VimState::enabled()
        } else {
            VimState::default()
        };
        // Plugin-defined themes are known by now (the hosts were built first),
        // so an unknown name is a real mistake worth reporting.
        if !self.apply_theme_name(&theme) {
            warnings.push(format!(
                "unknown theme `{}`; using dark (known: {})",
                theme,
                Theme::names().join(", ")
            ));
            self.apply_theme_name("dark");
        }
        self.message = None;
        if config.sidebar {
            self.sidebar.show();
        } else {
            self.sidebar.hide();
        }
        self.sidebar.set_show_hidden(config.show_hidden);
        let old_shell_pref = self.console_shell_pref().to_string();
        self.console_shell_windows = config.console_windows;
        self.console_shell_linux = config.console_linux;
        self.console_shell_macos = config.console_macos;
        if old_shell_pref != self.console_shell_pref() {
            // Apply the new shell choice on the next terminal open.
            self.shell = None;
            self.terminal_error = None;
        }
        self.keybindings = key_map;
        let (debug_adapters, debug_warnings) = crate::debug::adapters(&config.debug);
        self.debug_adapters = debug_adapters;
        warnings.extend(debug_warnings);
        self.config_path = config.path.clone();
        self.update_checks_enabled = config.check_updates && env_update_checks_enabled();
        warnings
    }

    /// The configured console shell for the current platform.
    pub fn console_shell_pref(&self) -> &str {
        if cfg!(target_os = "windows") {
            &self.console_shell_windows
        } else if cfg!(target_os = "macos") {
            &self.console_shell_macos
        } else {
            &self.console_shell_linux
        }
    }

    pub fn editor(&self) -> &Editor {
        &self.editors[self.active]
    }

    pub fn editor_mut(&mut self) -> &mut Editor {
        &mut self.editors[self.active]
    }

    // --- Plugins -----------------------------------------------------------

    /// Builds the context snapshot handed to plugin scripts.
    fn plugin_context(&self) -> EditorContext {
        let ed = self.editor();
        let (start, end) = ed.doc.selection_range();
        let pos = ed.doc.cursor_position();
        EditorContext {
            cursor: ed.doc.cursor(),
            selection_start: start,
            selection_end: end,
            has_selection: ed.doc.has_selection(),
            selected_text: ed.doc.selected_text(),
            line: pos.line,
            col: pos.col,
            doc_len: ed.doc.buffer().max_char_idx(),
            line_count: ed.doc.buffer().len_lines(),
            file_name: ed.title(),
            language: ed.language.name().to_string(),
            theme: self.theme_name.clone(),
            doc_text: ed.doc.text(),
        }
    }

    /// Applies a list of plugin actions to the active document.
    ///
    /// Actions with no preceding [`EditorAction::Wait`] run immediately; waits
    /// schedule the actions that follow, so an automation can play out over
    /// time. Pending actions are drained by [`App::tick`].
    fn apply_actions(&mut self, actions: Vec<EditorAction>) {
        self.schedule(actions);
        self.run_pending();
    }

    /// Turns a flat action list into a deadline for each action, honouring
    /// `Wait` as a running delay.
    fn schedule(&mut self, actions: Vec<EditorAction>) {
        let now = Instant::now();
        let mut delay = Duration::ZERO;
        for action in actions {
            match action {
                EditorAction::Wait(ms) => delay += Duration::from_millis(ms),
                other => self.pending.push_back((now + delay, other)),
            }
        }
    }

    /// Applies every pending action whose deadline has passed.
    fn run_pending(&mut self) {
        self.run_pending_at(Instant::now());
    }

    /// Like `run_pending`, but with an explicit clock (used by tests).
    fn run_pending_at(&mut self, now: Instant) {
        while let Some((at, _)) = self.pending.front() {
            if *at > now {
                break;
            }
            let (_, action) = self.pending.pop_front().expect("front checked");
            self.apply_action(action);
        }
    }

    /// True while scheduled actions are still waiting to run.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// How long the event loop may block before ticking again: short while an
    /// automation is playing, otherwise the idle poll interval.
    /// The last line the viewport needs highlights for, with a little context.
    fn highlight_target(&self) -> usize {
        let rows = self.terminal_size.1 as usize;
        self.editors
            .get(self.active)
            .map(|ed| ed.scroll_line + rows + 8)
            .unwrap_or(0)
    }

    pub fn poll_timeout(&self) -> Duration {
        // While highlighting is still catching up, poll briefly so the event
        // loop keeps stepping instead of sleeping on a long timeout.
        if let Some(ed) = self.editors.get(self.active) {
            if !ed.highlight_ready(self.highlight_target()) {
                return Duration::from_millis(5);
            }
        }
        match self.pending.front() {
            Some((at, _)) => {
                let remaining = at.saturating_duration_since(Instant::now());
                remaining.clamp(Duration::from_millis(5), Duration::from_millis(30))
            }
            None => Duration::from_millis(250),
        }
    }

    /// Applies a single action to the active document.
    fn apply_action(&mut self, action: EditorAction) {
        match action {
            EditorAction::Insert(text) => self.editor_mut().doc.insert_str(&text),
            EditorAction::InsertAt { at, text } => self.editor_mut().doc.insert_at(at, &text),
            EditorAction::DeleteRange { start, end } => {
                self.editor_mut().doc.delete_range(start, end)
            }
            EditorAction::DeleteSelection => self.editor_mut().doc.delete_selection(),
            EditorAction::Backspace => self.editor_mut().doc.backspace(),
            EditorAction::DeleteForward => self.editor_mut().doc.delete_forward(),
            EditorAction::InsertNewline => self.editor_mut().doc.insert_newline(),
            EditorAction::SetCursor(at) => self.editor_mut().doc.set_cursor(at),
            EditorAction::Select { anchor, head } => self.editor_mut().doc.select(anchor, head),
            EditorAction::SelectAll => self.editor_mut().doc.select_all(),
            EditorAction::MoveLeft { extend } => self.editor_mut().doc.move_left(extend),
            EditorAction::MoveRight { extend } => self.editor_mut().doc.move_right(extend),
            EditorAction::MoveUp { extend } => self.editor_mut().doc.move_up(extend),
            EditorAction::MoveDown { extend } => self.editor_mut().doc.move_down(extend),
            EditorAction::MoveWordForward { extend } => {
                self.editor_mut().doc.move_word_forward(extend)
            }
            EditorAction::MoveWordBackward { extend } => {
                self.editor_mut().doc.move_word_backward(extend)
            }
            EditorAction::MoveLineStart { extend } => self.editor_mut().doc.move_line_start(extend),
            EditorAction::MoveLineEnd { extend } => self.editor_mut().doc.move_line_end(extend),
            EditorAction::MoveDocStart { extend } => self.editor_mut().doc.move_doc_start(extend),
            EditorAction::MoveDocEnd { extend } => self.editor_mut().doc.move_doc_end(extend),
            EditorAction::Undo => self.editor_mut().doc.undo(),
            EditorAction::Redo => self.editor_mut().doc.redo(),
            EditorAction::Save => self.save(),
            EditorAction::Format => self.format_document(),
            EditorAction::SetLanguage(name) => {
                let lang = LanguageId::from_name(&name);
                self.editor_mut().set_language(lang);
            }
            EditorAction::SetCursorStyle(style) => {
                self.cursor_style = style;
                self.set_message(format!("Cursor style: {}", style.name()));
            }
            EditorAction::SetTheme(name) => {
                if !self.apply_theme_name(&name) {
                    self.set_error(format!("Unknown theme: {name}"));
                }
            }
            EditorAction::SetStatus(text) => self.custom_status = text,
            // Consumed by `schedule`; a stray one is a no-op.
            EditorAction::Wait(_) => {}
            EditorAction::Message(msg) => self.set_message(msg),
        }
    }

    /// Runs the named lifecycle hook (`on_buffer_open`, `on_buffer_save`) for
    /// every loaded Rhai plugin and TextWrite script, applying the actions they
    /// request.
    ///
    /// A hook that calls `save()` or `format()` cannot re-enter itself: the
    /// `in_hook` guard turns the nested call into a no-op. Missing hooks are
    /// silently skipped, so only scripts that opt in pay any cost.
    fn run_buffer_hooks(&mut self, name: &str) {
        if self.in_hook {
            return;
        }
        self.in_hook = true;
        let ctx = self.plugin_context();
        let mut actions = self.plugins.run_hook(name, &ctx);
        let mut denied = self.plugins.take_denied();
        actions.extend(self.scripts.run_hook(name, &ctx));
        for cap in self.scripts.take_denied() {
            if !denied.contains(&cap) {
                denied.push(cap);
            }
        }
        self.apply_actions(actions);
        self.report_denied(denied);
        self.in_hook = false;
        if matches!(name, "on_buffer_open" | "on_buffer_save") {
            self.refresh_vcs();
        }
    }

    /// Runs a Rhai plugin or TextWrite script command by title.
    pub fn run_plugin_command(&mut self, title: &str) {
        if let Some(name) = title.strip_prefix("Macro: ") {
            self.run_named_macro(name);
            return;
        }
        if title.starts_with("FT error: ") {
            if let Some((path, error)) = self
                .plugin_error_titles()
                .into_iter()
                .zip(self.plugin_load_failures.iter())
                .find_map(|(candidate, failure)| {
                    (candidate == title).then(|| (failure.0.clone(), failure.1.clone()))
                })
            {
                self.set_error(format!("{}: {}", path.display(), error));
            }
            return;
        }
        if self.run_builtin_command(title) {
            return;
        }
        let ctx = self.plugin_context();
        let (actions, denied) = if self.plugins.command_titles().iter().any(|t| t == title) {
            let actions = self.plugins.run_command(title, &ctx);
            (actions, self.plugins.take_denied())
        } else if self.scripts.has_command(title) {
            let actions = self.scripts.run_command(title, &ctx);
            (actions, self.scripts.take_denied())
        } else {
            self.set_error(format!("No command named '{title}'"));
            return;
        };
        self.set_message(format!("Ran {title}"));
        self.apply_actions(actions);
        self.report_denied(denied);
    }

    /// Shows a blocking message when a plugin asked for capabilities it was
    /// not granted. Actions needing them were already dropped.
    fn report_denied(&mut self, denied: Vec<Capability>) {
        if denied.is_empty() {
            return;
        }
        let names = denied
            .iter()
            .map(|cap| cap.name())
            .collect::<Vec<_>>()
            .join(", ");
        self.set_error(format!(
            "Plugin permission denied: {names} (declare it with `// permissions: …` or in ft.toml)"
        ));
    }

    /// Runs a built-in command by title, returning true when one matched.
    fn run_builtin_command(&mut self, title: &str) -> bool {
        match title {
            "Toggle sidebar" => {
                self.toggle_sidebar();
                true
            }
            "Open folder…" => {
                self.prompt = Prompt::OpenFolder {
                    input: self.sidebar.root().to_string_lossy().into_owned(),
                };
                true
            }
            "Manage plugins" => {
                self.open_plugin_manager();
                true
            }
            "Install plugin…" => {
                self.ask_install_plugin();
                true
            }
            "Cursor: bar" => {
                self.set_cursor_style_builtin(CursorStyle::Bar);
                true
            }
            "Cursor: block" => {
                self.set_cursor_style_builtin(CursorStyle::Block);
                true
            }
            "Cursor: underline" => {
                self.set_cursor_style_builtin(CursorStyle::Underline);
                true
            }
            "Reload config" => {
                self.reload_config();
                true
            }
            "Open config file" => {
                self.open_config_file();
                true
            }
            "Find in files…" => {
                self.prompt = Prompt::FindInFiles {
                    input: self.last_search.clone().unwrap_or_default(),
                };
                true
            }
            "Document symbols" => {
                self.show_document_symbols();
                true
            }
            "Rename symbol…" => {
                self.open_rename_prompt();
                true
            }
            "Format document" => {
                self.format_document();
                true
            }
            "Code actions" => {
                self.show_code_actions();
                true
            }
            "Toggle comment" => {
                self.toggle_comment();
                true
            }
            "Duplicate line" => {
                self.duplicate_line();
                true
            }
            "Delete line" => {
                self.delete_line();
                true
            }
            "Move line up" => {
                self.move_line_up();
                true
            }
            "Move line down" => {
                self.move_line_down();
                true
            }
            "Record macro" => {
                if self.recording.is_none() {
                    self.toggle_macro_recording();
                }
                true
            }
            "Stop recording" => {
                if self.recording.is_some() {
                    self.toggle_macro_recording();
                }
                true
            }
            "Replay macro" => {
                self.replay_last_macro();
                true
            }
            "Save macro…" => {
                self.prompt = Prompt::SaveMacro {
                    input: String::new(),
                };
                true
            }
            "Check for updates" => {
                self.begin_update_check(true);
                true
            }
            "VCS: Refresh" => {
                self.refresh_vcs();
                let label = self
                    .vcs
                    .head
                    .clone()
                    .unwrap_or_else(|| "no repository".into());
                self.set_message(format!("VCS refreshed ({label})"));
                true
            }
            "VCS: Status" => {
                self.show_vcs_status();
                true
            }
            "VCS: Log" => {
                self.show_vcs_log();
                true
            }
            "VCS: Next Hunk" => {
                self.goto_hunk(true);
                true
            }
            "VCS: Previous Hunk" => {
                self.goto_hunk(false);
                true
            }
            "VCS: Revert Hunk" => {
                self.revert_hunk();
                true
            }
            "VCS: Commit" => {
                self.request_commit();
                true
            }
            "Git: Diff file" => {
                self.show_git_diff_file();
                true
            }
            "Toggle focus mode" => {
                self.toggle_focus_mode();
                true
            }
            "Toggle spell check" => {
                self.toggle_spell_check();
                true
            }
            "Toggle fold" => {
                self.toggle_fold();
                true
            }
            "Fold all" => {
                self.fold_all();
                true
            }
            "Unfold all" => {
                self.unfold_all();
                true
            }
            "Run file" => {
                self.run_active_file();
                true
            }
            "Reload from disk" => {
                self.reload_active_from_disk();
                true
            }
            "OpenCode: fix selection" => {
                self.opencode_fix_selection();
                true
            }
            "OpenCode: fix file" => {
                self.opencode_fix_file();
                true
            }
            "OpenCode: explain diagnostics" => {
                self.opencode_explain_diagnostics();
                true
            }
            "OpenCode: bridge start" => {
                self.start_bridge();
                true
            }
            "OpenCode: bridge stop" => {
                self.stop_bridge();
                true
            }
            "OpenCode: bridge status" => {
                let status = self.bridge_status();
                self.set_message(status);
                true
            }
            "Problems" => {
                self.show_problems();
                true
            }
            "Find references" => {
                self.show_references();
                true
            }
            "Go to implementation" => {
                self.goto_implementation();
                true
            }
            "Workspace symbols" => {
                self.prompt = Prompt::WorkspaceSymbols {
                    input: String::new(),
                };
                true
            }
            "Run tests" => {
                self.run_project_tests();
                true
            }
            "Build project" => {
                self.run_project_build();
                true
            }
            "Debug: Start or Continue" => {
                self.start_or_continue_debug();
                true
            }
            "Debug: Stop" => {
                self.stop_debug();
                true
            }
            "Debug: Toggle Breakpoint" => {
                self.toggle_breakpoint();
                true
            }
            "Debug: Step Over" => {
                self.debug_step(DebugSession::next);
                true
            }
            "Debug: Step Into" => {
                self.debug_step(DebugSession::step_in);
                true
            }
            "Debug: Step Out" => {
                self.debug_step(DebugSession::step_out);
                true
            }
            "Debug: Focus Panel" => {
                if self.debug.is_some() {
                    self.debug_ui.open = true;
                    self.debug_ui.focus = true;
                } else {
                    self.set_error("No debug session");
                }
                true
            }
            _ => {
                if let Some(name) = title.strip_prefix("Theme: ") {
                    if !self.apply_theme_name(name) {
                        self.set_error(format!("Unknown theme: {name}"));
                    }
                    return true;
                }
                if let Some(rest) = title.strip_prefix("Console shell: ") {
                    let shell = if rest.starts_with("Default") {
                        "default"
                    } else if rest.contains("(cmd)") || rest.eq_ignore_ascii_case("cmd") {
                        "cmd"
                    } else if rest.contains("PowerShell 7") || rest.contains("(pwsh)") {
                        "pwsh"
                    } else if rest.contains("PowerShell") {
                        "powershell"
                    } else {
                        rest.trim()
                    };
                    self.set_console_shell(shell);
                    return true;
                }
                false
            }
        }
    }

    /// Runs a named command: a built-in id (see `Config::TEMPLATE`) or any
    /// command palette title, including plugin commands. Returns false when
    /// nothing matches, so callers can report it.
    pub fn run_command(&mut self, name: &str) -> bool {
        let id = name.trim().to_ascii_lowercase().replace([' ', '-'], "_");
        if self.run_command_id(&id) {
            return true;
        }
        if let Some(title) = self
            .command_titles()
            .into_iter()
            .find(|t| t.eq_ignore_ascii_case(name.trim()))
        {
            self.run_plugin_command(&title);
            return true;
        }
        false
    }

    /// Dispatches the built-in command ids used by `[keys]`.
    fn run_command_id(&mut self, id: &str) -> bool {
        match id {
            "save" => self.save(),
            "save_as" | "saveas" => {
                self.prompt = Prompt::SaveAs {
                    input: self.current_path(),
                }
            }
            "open" | "open_file" => {
                self.prompt = Prompt::OpenFile {
                    input: String::new(),
                }
            }
            "new" | "new_buffer" => self.new_buffer(),
            "close" | "close_buffer" | "close_tab" => self.close_buffer(),
            "quit" | "quit_force" => self.quit(),
            "undo" => self.editor_mut().doc.undo(),
            "redo" => self.editor_mut().doc.redo(),
            "select_all" => self.editor_mut().doc.select_all(),
            "clear_selection" => {
                self.editor_mut().doc.collapse_selection();
                self.message = None;
            }
            "copy" => self.copy(),
            "cut" => self.cut(),
            "paste" => self.paste(),
            "find" => {
                self.prompt = Prompt::Find {
                    input: self.last_search.clone().unwrap_or_default(),
                }
            }
            "find_next" => self.find_next(SearchDirection::Forward),
            "find_prev" | "find_previous" => self.find_next(SearchDirection::Backward),
            "replace" => {
                self.prompt = Prompt::Replace {
                    find: self.last_search.clone().unwrap_or_default(),
                    replace: String::new(),
                    on_replace: false,
                }
            }
            "goto_line" => {
                self.prompt = Prompt::GotoLine {
                    input: String::new(),
                }
            }
            "language" | "set_language" => {
                self.prompt = Prompt::Language {
                    input: String::new(),
                    selected: 0,
                }
            }
            "command_palette" | "palette" => {
                self.prompt = Prompt::Command {
                    input: String::new(),
                }
            }
            "file_finder" | "goto_file" => self.open_file_finder(),
            "toggle_console" | "console" => self.console_visible = !self.console_visible,
            "repl" | "textwrite_repl" => {
                self.prompt = Prompt::Eval {
                    input: String::new(),
                }
            }
            "cursor_above" => self.editor_mut().doc.add_caret_above(),
            "cursor_below" => self.editor_mut().doc.add_caret_below(),
            "complete" => self.trigger_completion(),
            "hover" => self.show_hover(),
            "definition" | "goto_definition" => self.goto_definition(),
            "eval" | "eval_textwrite" => {
                self.prompt = Prompt::Eval {
                    input: String::new(),
                }
            }
            "run_automation" | "automation" => {
                self.prompt = Prompt::Automation {
                    input: String::new(),
                }
            }
            "toggle_theme" => self.toggle_theme(),
            "toggle_sidebar" => self.toggle_sidebar(),
            "open_folder" => {
                self.prompt = Prompt::OpenFolder {
                    input: self.sidebar.root().to_string_lossy().into_owned(),
                }
            }
            "manage_plugins" => self.open_plugin_manager(),
            "install_plugin" => self.ask_install_plugin(),
            "cursor_bar" => self.set_cursor_style_builtin(CursorStyle::Bar),
            "cursor_block" => self.set_cursor_style_builtin(CursorStyle::Block),
            "cursor_underline" => self.set_cursor_style_builtin(CursorStyle::Underline),
            "help" => self.show_help = true,
            "next_tab" | "next_buffer" => self.next_tab(),
            "prev_tab" | "previous_tab" => self.prev_tab(),
            "reload_config" => self.reload_config(),
            "open_config" | "open_config_file" => self.open_config_file(),
            "find_in_files" | "search_in_files" | "grep" => {
                self.prompt = Prompt::FindInFiles {
                    input: self.last_search.clone().unwrap_or_default(),
                }
            }
            "document_symbols" | "symbols" | "outline" => self.show_document_symbols(),
            "rename_symbol" | "rename" => self.open_rename_prompt(),
            "format_document" | "format" => self.format_document(),
            "code_actions" | "code_action" => self.show_code_actions(),
            "toggle_comment" | "comment" => self.toggle_comment(),
            "duplicate_line" => self.duplicate_line(),
            "delete_line" => self.delete_line(),
            "move_line_up" => self.move_line_up(),
            "move_line_down" => self.move_line_down(),
            "select_next_occurrence" | "add_cursor_to_next" => self.select_next_occurrence(),
            "record_macro" => self.toggle_macro_recording(),
            "replay_macro" => self.replay_last_macro(),
            "save_macro" => {
                self.prompt = Prompt::SaveMacro {
                    input: String::new(),
                }
            }
            "check_updates" | "check_for_updates" | "update_check" => self.begin_update_check(true),
            "console_shell_default" | "set_console_shell_default" => {
                self.set_console_shell("default")
            }
            "console_shell_cmd" | "set_console_shell_cmd" => self.set_console_shell("cmd"),
            "console_shell_powershell" | "set_console_shell_powershell" => {
                self.set_console_shell("powershell")
            }
            "console_shell_pwsh" | "set_console_shell_pwsh" => self.set_console_shell("pwsh"),
            "console_shell_bash" | "set_console_shell_bash" => self.set_console_shell("bash"),
            "console_shell_zsh" | "set_console_shell_zsh" => self.set_console_shell("zsh"),
            "console_shell_fish" | "set_console_shell_fish" => self.set_console_shell("fish"),
            "console_shell_sh" | "set_console_shell_sh" => self.set_console_shell("sh"),
            "install_language_server" | "install_lsp" => {
                let language = self.editor().language;
                self.offer_lsp_install(language);
            }
            "retry_language_server" | "retry_lsp" => {
                let language = self.editor().language;
                self.lsp.retry(language);
                self.set_message(format!("Retrying the {} language server", language.name()));
            }
            "split_pane_right" | "split_pane" | "split_horizontal" => {
                self.split_active(SplitDirection::Horizontal);
            }
            "split_pane_down" | "split_vertical" => {
                self.split_active(SplitDirection::Vertical);
            }
            "close_pane" | "close_split" => self.close_buffer(),
            "focus_next_pane" | "next_pane" => self.focus_pane(1),
            "focus_previous_pane" | "prev_pane" | "previous_pane" => self.focus_pane(-1),
            "restore_default_status_line" | "clear_status" => {
                self.custom_status = None;
                self.set_message("Status line restored");
            }
            "git_refresh" | "refresh_git" | "vcs_refresh" | "refresh_vcs" => {
                self.refresh_vcs();
                let label = self
                    .vcs
                    .head
                    .clone()
                    .unwrap_or_else(|| "no repository".into());
                self.set_message(format!("VCS refreshed ({label})"));
            }
            "git_status" | "vcs_status" => self.show_vcs_status(),
            "vcs_log" | "log" => self.show_vcs_log(),
            "vcs_next_hunk" | "next_hunk" => self.goto_hunk(true),
            "vcs_prev_hunk" | "previous_hunk" | "prev_hunk" => self.goto_hunk(false),
            "vcs_revert_hunk" | "revert_hunk" => self.revert_hunk(),
            "vcs_commit" | "commit" => self.request_commit(),
            "git_diff_file" | "git_diff" => self.show_git_diff_file(),
            "toggle_focus_mode" | "focus_mode" => self.toggle_focus_mode(),
            "toggle_spell_check" | "spell_check" => self.toggle_spell_check(),
            "command_line" | "command_bar" => {
                self.prompt = Prompt::CommandLine {
                    input: String::new(),
                }
            }
            "vim" | "toggle_vim" => self.toggle_vim(),
            "toggle_inline_diagnostics" | "inline_diagnostics" => {
                self.inline_diagnostics = !self.inline_diagnostics;
                self.set_message(if self.inline_diagnostics {
                    "Inline diagnostics on"
                } else {
                    "Inline diagnostics off"
                });
            }
            _ => {
                if let Some(name) = id.strip_prefix("theme_") {
                    return self.apply_theme_name(&name.replace('_', "-"));
                }
                if let Some(name) = id.strip_prefix("macro_") {
                    self.run_named_macro(name);
                } else {
                    return false;
                }
            }
        }
        true
    }

    /// Prompts for a new symbol name (LSP rename), prefilled with the word
    /// under the cursor.
    fn open_rename_prompt(&mut self) {
        let input = self.editor().doc.word_under_cursor().unwrap_or_default();
        self.prompt = Prompt::Rename { input };
    }

    /// The active buffer's path, or an empty string when it has none.
    fn current_path(&self) -> String {
        self.editor()
            .doc
            .path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Re-reads `config.toml`, applying settings and keybindings immediately.
    pub fn reload_config(&mut self) {
        let config = Config::load_from(self.config_path.clone().or_else(Config::path));
        let path = config.path.clone();
        let loaded = config.loaded;
        let warnings = self.apply_config(config);
        if !warnings.is_empty() {
            self.set_error(format!("fast-text: {}", warnings.join("; ")));
        } else {
            match path {
                Some(p) if loaded => self.set_message(format!("Reloaded {}", p.display())),
                Some(p) => self.set_message(format!("No config at {}", p.display())),
                None => self.set_message("Reloaded defaults"),
            }
        }
    }

    /// Opens `config.toml`, writing the commented template when it is missing.
    pub fn open_config_file(&mut self) {
        let Some(path) = self.config_path.clone().or_else(Config::path) else {
            self.set_error("fast-text: cannot locate a config path (HOME is unset)");
            return;
        };
        if !path.exists() {
            if let Err(e) = Config::write_template(&path) {
                self.set_error(format!("Cannot create {}: {e}", path.display()));
                return;
            }
            self.set_message(format!("Created {}", path.display()));
        }
        self.config_path = Some(path.clone());
        self.open_path(path);
    }

    // --- Self-update -------------------------------------------------------

    /// Starts a release check. Automatic checks are throttled by the on-disk
    /// record; manual ones (Alt+U, the palette) always run.
    pub fn begin_update_check(&mut self, manual: bool) {
        if !self.update_checks_enabled {
            if manual {
                self.set_error("Update checks are off (set check_updates = true in config.toml)");
            }
            return;
        }
        if matches!(
            self.update,
            UpdateState::Checking | UpdateState::Installing { .. }
        ) {
            return;
        }
        if !manual {
            if let Some(record) = self.update_record() {
                if let Some(last) = record.last_check {
                    if fast_text_update::now_secs().saturating_sub(last)
                        < fast_text_update::CHECK_INTERVAL_SECS
                    {
                        return;
                    }
                }
                // A release the user declined stays quiet until a newer one ships.
                if record.latest.is_some() && record.latest == record.declined {
                    return;
                }
            }
        }
        self.update = UpdateState::Checking;
        if manual {
            self.set_message("Checking for updates…");
        }
        let Some(tx) = self.update_sender() else {
            self.update = UpdateState::Idle;
            return;
        };
        spawn_worker(move || {
            let result = fast_text_update::latest_release(10);
            let _ = tx.send(UpdateEvent::Checked { manual, result });
        });
    }

    /// Handles a key while the update dialog is open.
    fn handle_update_key(&mut self, key: KeyEvent) -> bool {
        let yes = matches!(key.code, KeyCode::Char('y' | 'Y') | KeyCode::Enter);
        let no = matches!(key.code, KeyCode::Char('n' | 'N') | KeyCode::Esc);
        match self.update.clone() {
            UpdateState::Available { tag } => {
                if yes {
                    self.begin_update_install(tag);
                } else if no {
                    self.record_declined_update();
                    self.update = UpdateState::Idle;
                    self.set_message("Update postponed — Alt+U checks again");
                }
            }
            UpdateState::ReadyToRestart { tag } => {
                if yes {
                    self.restart_after_update(&tag);
                } else if no {
                    self.update = UpdateState::Idle;
                    self.set_message(format!("{tag} is installed — restart Fast Text to use it"));
                }
            }
            // A failed update closes on any key; an install runs to the end.
            UpdateState::Failed { .. } => self.update = UpdateState::Idle,
            UpdateState::Installing { .. } | UpdateState::Checking | UpdateState::Idle => {}
        }
        true
    }

    /// Runs the action of a clicked update-dialog button.
    fn run_update_button(&mut self, button: UpdateButton) {
        match (button, self.update.clone()) {
            (UpdateButton::Yes, UpdateState::Available { tag }) => self.begin_update_install(tag),
            (UpdateButton::No, UpdateState::Available { .. }) => {
                self.record_declined_update();
                self.update = UpdateState::Idle;
                self.set_message("Update postponed — Alt+U checks again");
            }
            (UpdateButton::Restart, UpdateState::ReadyToRestart { tag }) => {
                self.restart_after_update(&tag)
            }
            (UpdateButton::Later | UpdateButton::No, UpdateState::ReadyToRestart { .. }) => {
                self.update = UpdateState::Idle;
                self.set_message("Restart Fast Text later to finish the update");
            }
            (UpdateButton::Close | UpdateButton::No | UpdateButton::Later, _) => {
                self.update = UpdateState::Idle
            }
            _ => {}
        }
    }

    /// Downloads the release in the background and swaps the binaries in place.
    fn begin_update_install(&mut self, tag: String) {
        self.update = UpdateState::Installing {
            tag: tag.clone(),
            message: "Starting…".into(),
            fraction: Some(0.02),
        };
        let Some(tx) = self.update_sender() else {
            self.update = UpdateState::Failed {
                tag: Some(tag),
                error: "no update worker available".to_string(),
            };
            return;
        };
        spawn_worker(move || {
            let progress_tx = tx.clone();
            let result = fast_text_update::download_and_install(&tag, &mut |progress| {
                let _ = progress_tx.send(UpdateEvent::Progress {
                    message: progress.message,
                    fraction: progress.fraction,
                });
            });
            let _ = tx.send(UpdateEvent::Installed { tag, result });
        });
    }

    /// Spawns the freshly updated editor and quits this one.
    fn restart_after_update(&mut self, tag: &str) {
        match spawn_restarted_editor() {
            Ok(()) => self.should_quit = true,
            Err(e) => {
                let error = format!("Could not restart automatically: {e}");
                self.update = UpdateState::Failed {
                    tag: Some(tag.to_string()),
                    error: error.clone(),
                };
                self.set_error(error);
            }
        }
    }

    /// Drains messages from the update workers (called on every tick).
    fn poll_update_events(&mut self) {
        let mut events = Vec::new();
        if let Some(rx) = &self.update_rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            self.apply_update_event(event);
        }
    }

    /// Folds one worker message into the dialog state.
    fn apply_update_event(&mut self, event: UpdateEvent) {
        match event {
            UpdateEvent::Checked { manual, result } => match result {
                Ok(Some(release)) => {
                    let declined = self.note_update_check(Some(&release.tag));
                    // GitHub names its newest release whether or not it is
                    // newer than this build; only offer a real upgrade.
                    if !fast_text_update::is_newer(&release.version, env!("CARGO_PKG_VERSION")) {
                        if manual {
                            self.set_message(format!(
                                "Fast Text v{} is up to date",
                                env!("CARGO_PKG_VERSION")
                            ));
                        }
                        self.update = UpdateState::Idle;
                        return;
                    }
                    // Never nag about a release the user already declined.
                    if !manual && declined.as_deref() == Some(release.tag.as_str()) {
                        self.update = UpdateState::Idle;
                        return;
                    }
                    self.update = UpdateState::Available {
                        tag: release.tag.clone(),
                    };
                    self.set_message(format!(
                        "Fast Text {} is available (you have v{})",
                        release.tag,
                        env!("CARGO_PKG_VERSION")
                    ));
                }
                Ok(None) => {
                    self.note_update_check(None);
                    if manual {
                        self.set_message(format!(
                            "Fast Text v{} is up to date",
                            env!("CARGO_PKG_VERSION")
                        ));
                    }
                    self.update = UpdateState::Idle;
                }
                Err(error) => {
                    self.note_update_check(None);
                    if manual {
                        self.set_error(format!("Update check failed: {error}"));
                    }
                    // Offline at startup is normal life, not an error.
                    self.update = UpdateState::Idle;
                }
            },
            UpdateEvent::Progress { message, fraction } => {
                if let UpdateState::Installing { tag, .. } = &self.update {
                    self.update = UpdateState::Installing {
                        tag: tag.clone(),
                        message,
                        fraction,
                    };
                }
            }
            UpdateEvent::Installed { tag, result } => match result {
                Ok(_replaced) => {
                    self.update = UpdateState::ReadyToRestart { tag: tag.clone() };
                    self.set_message(format!("{tag} installed — restart Fast Text to finish"));
                }
                Err(error) => {
                    self.update = UpdateState::Failed {
                        tag: Some(tag),
                        error: error.clone(),
                    };
                    self.set_error(format!("Update failed: {error}"));
                }
            },
        }
    }

    /// Records that a check ran (and what it found), returning the declined
    /// tag so callers can decide whether to nag.
    fn note_update_check(&mut self, latest: Option<&str>) -> Option<String> {
        let path = self.update_record_path.clone()?;
        let mut record = fast_text_update::load_record(&path);
        record.last_check = Some(fast_text_update::now_secs());
        if let Some(latest) = latest {
            record.latest = Some(latest.to_string());
        }
        let declined = record.declined.clone();
        let _ = fast_text_update::save_record(&path, &record);
        declined
    }

    /// Remembers that the user said no to the offered release.
    fn record_declined_update(&mut self) {
        if let UpdateState::Available { tag } = &self.update {
            let tag = tag.clone();
            if let Some(path) = self.update_record_path.clone() {
                let mut record = fast_text_update::load_record(&path);
                record.declined = Some(tag);
                let _ = fast_text_update::save_record(&path, &record);
            }
        }
    }

    /// The last check record, if this machine has somewhere to keep one.
    fn update_record(&self) -> Option<fast_text_update::CheckRecord> {
        self.update_record_path
            .as_ref()
            .map(|path| fast_text_update::load_record(path))
    }

    /// Lazily creates the channel the worker threads report back through.
    fn update_sender(&mut self) -> Option<Sender<UpdateEvent>> {
        if self.update_tx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.update_tx = Some(tx.clone());
            self.update_rx = Some(rx);
        }
        self.update_tx.clone()
    }

    /// Command-palette entries for extensions that failed to load.
    ///
    /// Each entry carries the extension path and its first parse/load error,
    /// so a bad manifest is distinguishable from a broken script.
    pub fn plugin_error_titles(&self) -> Vec<String> {
        self.plugin_load_failures
            .iter()
            .map(|(path, error)| {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                format!("FT error: {name} — {error} ({})", path.display())
            })
            .collect()
    }

    /// Every registered command title: built-ins, Rhai plugins, TextWrite scripts.
    pub fn command_titles(&self) -> Vec<String> {
        let mut titles: Vec<String> = BUILTIN_COMMANDS.iter().map(|s| s.to_string()).collect();
        titles.extend(self.theme_titles());
        titles.extend(self.console_shell_titles());
        titles.extend(self.plugins.command_titles());
        titles.extend(self.scripts.command_titles());
        titles.extend(self.macro_command_titles());
        titles.extend(self.plugin_error_titles());
        titles.sort();
        titles.dedup();
        titles
    }

    /// Command titles matching a fuzzy query, best match first.
    pub fn command_matches(&self, query: &str) -> Vec<String> {
        if query.trim().is_empty() {
            return self.command_titles();
        }
        let mut scored: Vec<(i64, String)> = self
            .command_titles()
            .into_iter()
            .filter_map(|title| {
                fast_text_core::fuzzy::fuzzy_match(query, &title).map(|score| (score, title))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, title)| title).collect()
    }

    /// Opens the fuzzy file finder rooted at the explorer's folder.
    pub fn open_file_finder(&mut self) {
        let root = self.sidebar.root().to_path_buf();
        match &mut self.file_finder {
            Some(finder) if finder.root() == root => finder.refresh(),
            _ => self.file_finder = Some(FileFinder::new(root)),
        }
        self.prompt = Prompt::FileFinder {
            input: String::new(),
            selected: 0,
        };
    }

    /// The current fuzzy file matches for the finder prompt.
    pub fn file_matches(&self, query: &str) -> Vec<fast_text_core::fuzzy::FileHit> {
        self.file_finder
            .as_ref()
            .map(|finder| finder.search(query, 8))
            .unwrap_or_default()
    }

    /// Evaluates a TextWrite snippet against the active buffer, applying any
    /// editor actions it requests and showing the resulting value.
    pub fn eval_script(&mut self, source: &str) {
        if source.trim().is_empty() {
            return;
        }
        let ctx = self.plugin_context();
        match self.scripts.eval(source, &ctx) {
            Ok(value) => {
                let actions = self.scripts.take_actions();
                let messaged = actions
                    .iter()
                    .any(|a| matches!(a, EditorAction::Message(_)));
                self.apply_actions(actions);
                if !messaged && !matches!(value, fast_text_textwrite::Value::None) {
                    self.set_message(value.to_display());
                }
            }
            Err(e) => self.set_error(format!("{e}")),
        }
    }

    /// Compiles and runs a TextWrite automation file against the active buffer.
    ///
    /// The file is compiled first (imports resolved) so mistakes surface before
    /// anything runs; its queued actions are then scheduled, honouring `wait`.
    pub fn run_automation(&mut self, path: &str) {
        let path = path.trim();
        if path.is_empty() {
            return;
        }
        if let Err(e) = self.scripts.compile_file(path) {
            self.set_error(format!("{e}"));
            return;
        }
        let ctx = self.plugin_context();
        match self.scripts.run_file(path, &ctx) {
            Ok(actions) => {
                self.set_message(format!("Running automation: {path}"));
                self.apply_actions(actions);
            }
            Err(e) => self.set_error(format!("{e}")),
        }
    }

    // --- Languages ---------------------------------------------------------

    /// Language names matching a substring query, prefix matches first.
    pub fn language_matches(&self, query: &str) -> Vec<&'static str> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.language_names.clone();
        }
        let mut hits: Vec<&'static str> = self
            .language_names
            .iter()
            .copied()
            .filter(|n| n.to_ascii_lowercase().contains(&q))
            .collect();
        hits.sort_by_key(|n| !n.to_ascii_lowercase().starts_with(&q));
        hits
    }

    /// Switches the active buffer to the named language.
    pub fn set_language_by_name(&mut self, name: &str) {
        let lang = LanguageId::from_name(name);
        self.editor_mut().set_language(lang);
        self.set_message(format!("Language set to {}", lang.name()));
    }

    // --- Language servers --------------------------------------------------

    /// Called once per event-loop iteration: plays back any scheduled
    /// automation actions, then keeps servers in sync with edits and picks up
    /// freshly published diagnostics.
    pub fn tick(&mut self) {
        self.poll_terminal();
        self.poll_debug();
        self.poll_bridge();
        if self.last_disk_check.elapsed() >= Duration::from_secs(1) {
            self.check_disk_changes();
        }
        self.poll_vcs();
        self.poll_update_events();
        self.poll_lsp_install_events();
        self.run_pending();
        // Keep highlighting ahead of the viewport without ever blocking a
        // frame: process a bounded number of lines per tick.
        let target = self.highlight_target();
        if let Some(ed) = self.editors.get_mut(self.active) {
            ed.step_highlight_to(target, 4000);
        }
        if !self.lsp.is_enabled() {
            return;
        }
        // Sync every open editor so background buffers stay current too. The
        // first missing server with an install recipe becomes a consent offer;
        // only one dialog is shown at a time.
        let mut missing = None;
        for ed in &self.editors {
            if let Some(lang) = self.lsp.sync(ed) {
                missing.get_or_insert(lang);
            }
        }
        if let Some(lang) = missing {
            self.offer_lsp_install(lang);
        }
    }

    /// Shows the consent dialog for a missing language server, if we know one.
    /// Explicit palette commands can re-offer a language the user declined;
    /// the automatic path goes through `LspManager::sync` first.
    fn offer_lsp_install(&mut self, language: fast_text_syntax::LanguageId) {
        if self.lsp_install.is_dialog_open() {
            return;
        }
        let Some(hint) = crate::lsp::install_hint(language) else {
            if language.lsp_id().is_some() {
                self.set_message(format!(
                    "No automatic install is known for {} — see the docs for its language server",
                    language.name()
                ));
            }
            return;
        };
        self.lsp.mark_offered(language);
        self.lsp_install = LspInstallState::Offer { hint };
    }

    /// Skips the install for this session, remembering the choice in the LSP
    /// manager so the offer does not reappear on every tick.
    fn decline_lsp_install(&mut self, hint: &InstallHint) {
        self.lsp.decline(hint.language);
        self.lsp_install = LspInstallState::Idle;
        self.set_message(format!(
            "{} left uninstalled — run '{}' to enable LSP later",
            hint.program,
            hint.command_line()
        ));
    }

    /// Runs the consented install command on a background worker. Nothing is
    /// spawned until the user explicitly accepts the dialog.
    fn begin_lsp_install(&mut self, hint: &InstallHint) {
        let language = hint.language;
        let program = hint.program.clone();
        self.lsp_install = LspInstallState::Installing {
            language,
            program: program.clone(),
        };
        let command = hint.command.clone();
        let Some(tx) = self.lsp_install_sender() else {
            self.lsp_install = LspInstallState::Failed {
                language,
                error: "no installer worker available".to_string(),
            };
            return;
        };
        spawn_worker(move || {
            let result = run_install_command(&command);
            let _ = tx.send(LspInstallEvent::Finished { language, result });
        });
    }

    /// Lazily creates the channel installer threads report back through.
    fn lsp_install_sender(&mut self) -> Option<Sender<LspInstallEvent>> {
        if self.lsp_install_tx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.lsp_install_tx = Some(tx.clone());
            self.lsp_install_rx = Some(rx);
        }
        self.lsp_install_tx.clone()
    }

    /// Drains installer events (called on every tick).
    fn poll_lsp_install_events(&mut self) {
        let mut events = Vec::new();
        if let Some(rx) = &self.lsp_install_rx {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        for event in events {
            self.apply_lsp_install_event(event);
        }
    }

    /// Folds one installer result into the dialog state.
    fn apply_lsp_install_event(&mut self, event: LspInstallEvent) {
        let LspInstallEvent::Finished { language, result } = event;
        match result {
            Ok(()) => {
                // Forget the missing-server decision so the next tick probes
                // PATH again and starts the freshly installed server.
                self.lsp.retry(language);
                self.lsp_install = LspInstallState::Idle;
                self.set_message(format!(
                    "Language server installed — starting it for {}",
                    language.name()
                ));
            }
            Err(error) => {
                self.lsp.decline(language);
                self.lsp_install = LspInstallState::Failed {
                    language,
                    error: error.clone(),
                };
                self.set_error(format!("Language-server install failed: {error}"));
            }
        }
    }

    /// Handles keys while the install dialog is open.
    fn handle_lsp_install_key(&mut self, key: KeyEvent) -> bool {
        let yes = matches!(key.code, KeyCode::Char('y' | 'Y') | KeyCode::Enter);
        let no = matches!(key.code, KeyCode::Char('n' | 'N') | KeyCode::Esc);
        match self.lsp_install.clone() {
            LspInstallState::Offer { hint } => {
                if yes {
                    self.begin_lsp_install(&hint);
                } else if no {
                    self.decline_lsp_install(&hint);
                }
            }
            // A failure closes on any key; a running install runs to the end.
            LspInstallState::Failed { .. } => self.lsp_install = LspInstallState::Idle,
            LspInstallState::Installing { .. } | LspInstallState::Idle => {}
        }
        true
    }

    /// Diagnostics for the active buffer.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        self.lsp.diagnostics(self.editor())
    }

    /// The most severe diagnostic covering a given line, if any.
    pub fn diagnostic_for_line(&self, line: usize) -> Option<Diagnostic> {
        self.diagnostics()
            .into_iter()
            .filter(|d| d.range.start.line as usize <= line && line <= d.range.end.line as usize)
            .min_by_key(|d| match d.severity() {
                Severity::Error => 0,
                Severity::Warning => 1,
                Severity::Information => 2,
                Severity::Hint => 3,
            })
    }

    /// A compact diagnostics summary like `2 errors, 1 warning`.
    pub fn diagnostics_summary(&self, diags: &[Diagnostic]) -> Option<String> {
        if diags.is_empty() {
            return None;
        }
        let (mut e, mut w, mut i) = (0, 0, 0);
        for d in diags {
            match d.severity() {
                Severity::Error => e += 1,
                Severity::Warning => w += 1,
                Severity::Information | Severity::Hint => i += 1,
            }
        }
        let mut parts = Vec::new();
        if e > 0 {
            parts.push(format!("{e} error{}", plural(e)));
        }
        if w > 0 {
            parts.push(format!("{w} warning{}", plural(w)));
        }
        if i > 0 {
            parts.push(format!("{i} info"));
        }
        Some(parts.join(", "))
    }

    /// Requests completions at the cursor and opens the popup.
    pub fn trigger_completion(&mut self) {
        let start = self.identifier_start();
        match self.lsp.completion(self.editor()) {
            Ok(items) if !items.is_empty() => {
                self.completion = Some(CompletionState {
                    items,
                    selected: 0,
                    prefix_start: start,
                });
            }
            Ok(_) => self.set_message("No completions"),
            Err(e) => self.set_error(e),
        }
    }

    /// Character index where the identifier before the cursor begins.
    fn identifier_start(&self) -> usize {
        let ed = self.editor();
        let cursor = ed.doc.cursor();
        let chars: Vec<char> = ed.doc.text().chars().collect();
        let mut start = cursor.min(chars.len());
        while start > 0 {
            let c = chars[start - 1];
            if c.is_alphanumeric() || c == '_' {
                start -= 1;
            } else {
                break;
            }
        }
        start
    }

    /// Accepts the selected completion.
    fn accept_completion(&mut self) {
        let Some(state) = self.completion.take() else {
            return;
        };
        let Some(item) = state.items.get(state.selected) else {
            return;
        };
        let start = state.prefix_start;
        let end = self.editor().doc.cursor();
        if start <= end {
            let insertion = item.insertion().to_string();
            let ed = self.editor_mut();
            if start < end {
                ed.doc.delete_range(start, end);
            }
            ed.doc.insert_str(&insertion);
        }
    }

    fn move_completion(&mut self, delta: isize) {
        if let Some(state) = &mut self.completion {
            let len = state.items.len();
            if len == 0 {
                return;
            }
            let next = (state.selected as isize + delta).rem_euclid(len as isize);
            state.selected = next as usize;
        }
    }

    /// Shows hover information at the cursor.
    pub fn show_hover(&mut self) {
        match self.lsp.hover(self.editor()) {
            Ok(Some(text)) => self.set_message(text.replace('\n', "  ")),
            Ok(None) => self.set_message("No hover information"),
            Err(e) => self.set_error(e),
        }
    }

    /// Jumps to the definition of the symbol under the cursor.
    pub fn goto_definition(&mut self) {
        match self.lsp.definition(self.editor()) {
            Ok(Some(loc)) => {
                let Some(path) = fast_text_lsp::uri_to_path(&loc.uri) else {
                    self.set_error("Definition location has an unsupported URI");
                    return;
                };
                let target = self
                    .editors
                    .iter()
                    .position(|e| e.doc.path().is_some_and(|p| *p == path));
                let idx = match target {
                    Some(i) => i,
                    None => match Editor::open(path.clone()) {
                        Ok(e) => {
                            self.editors.push(e);
                            self.editors.len() - 1
                        }
                        Err(e) => {
                            self.set_error(format!("Cannot open {}: {e}", path.display()));
                            return;
                        }
                    },
                };
                self.active = idx;
                let line = loc.range.start.line as usize;
                let col = loc.range.start.character as usize;
                let ed = &mut self.editors[self.active];
                let index = ed.doc.index_of(fast_text_core::Position::new(line, col));
                ed.doc.set_cursor(index);
                self.set_message("Jumped to definition");
            }
            Ok(None) => self.set_message("No definition found"),
            Err(e) => self.set_error(e),
        }
    }

    /// Renames the symbol under the cursor via the language server.
    fn rename_symbol(&mut self, new_name: &str) {
        if new_name.is_empty() {
            self.set_error("Rename needs a new name");
            return;
        }
        match self.lsp.rename(self.editor(), new_name) {
            Ok(edit) if edit.is_empty() => self.set_message("Rename produced no changes"),
            Ok(edit) => self.apply_workspace_edit(&edit),
            Err(e) => self.set_error(format!("Rename: {e}")),
        }
    }

    /// Formats the active document via the language server.
    fn format_document(&mut self) {
        let edits = match self.lsp.format(self.editor()) {
            Ok(edits) => edits,
            Err(e) => {
                self.set_error(format!("Format: {e}"));
                return;
            }
        };
        if edits.is_empty() {
            self.set_message("Already formatted");
            return;
        }
        let ranges: Vec<(usize, usize, String)> = {
            let doc = &self.editor().doc;
            edits
                .iter()
                .map(|te| {
                    let (s, e) = lsp_range_to_chars(doc, &te.range);
                    (s, e, te.new_text.clone())
                })
                .collect()
        };
        self.editor_mut().doc.apply_edits(&ranges);
        self.set_message(format!("Formatted ({} edit(s))", edits.len()));
    }

    /// Offers the server's code actions for the cursor in the picker.
    fn show_code_actions(&mut self) {
        let actions = match self.lsp.code_actions(self.editor()) {
            Ok(actions) => actions,
            Err(e) => {
                self.set_error(format!("Code actions: {e}"));
                return;
            }
        };
        let mut items = Vec::new();
        let mut edits = Vec::new();
        for action in actions {
            let Some(edit) = action.edit else {
                // Command-only actions need an `executeCommand` round-trip.
                continue;
            };
            if edit.is_empty() {
                continue;
            }
            let badge = action
                .kind
                .as_deref()
                .and_then(|k| k.split('.').next())
                .unwrap_or("");
            items.push(PickerItem::new(action.title).with_badge(badge));
            edits.push(edit);
        }
        if items.is_empty() {
            self.set_message("No applicable code actions");
            return;
        }
        self.picker_kind = PickerKind::Generic;
        self.picker_action = PickerAction::Edits(edits);
        self.picker.open("Code actions", items);
    }

    /// Shows the document outline in the picker.
    fn show_document_symbols(&mut self) {
        match self.lsp.document_symbols(self.editor()) {
            Ok(symbols) => self.show_symbols("Symbols", symbols),
            Err(e) => self.set_error(format!("Symbols: {e}")),
        }
    }

    /// Opens the picker on a list of document symbols.
    fn show_symbols(&mut self, title: &str, symbols: Vec<fast_text_lsp::DocumentSymbol>) {
        if symbols.is_empty() {
            self.set_message("No symbols");
            return;
        }
        let current = self.editor().doc.path().map(Path::to_path_buf);
        let mut items = Vec::new();
        let mut targets = Vec::new();
        for symbol in symbols {
            let path = symbol
                .uri
                .as_deref()
                .and_then(fast_text_lsp::uri_to_path)
                .or_else(|| current.clone());
            let Some(path) = path else {
                continue;
            };
            let line = symbol.range.start.line as usize;
            let col = self.utf16_col_for(&path, line, symbol.range.start.character as usize);
            let badge = symbol.kind_badge();
            let mut item = PickerItem::new(symbol.name).with_badge(badge);
            if let Some(detail) = symbol.detail {
                item = item.with_detail(detail);
            }
            items.push(item);
            targets.push(JumpTarget { path, line, col });
        }
        if items.is_empty() {
            self.set_message("No symbols");
            return;
        }
        self.picker_kind = PickerKind::Generic;
        self.picker_action = PickerAction::Locations(targets);
        self.picker.open(title, items);
    }

    /// Opens the picker on a list of LSP locations.
    fn show_locations(&mut self, title: &str, locations: Vec<fast_text_lsp::Location>) {
        let mut items = Vec::new();
        let mut targets = Vec::new();
        for location in locations {
            let Some(path) = fast_text_lsp::uri_to_path(&location.uri) else {
                continue;
            };
            let line = location.range.start.line as usize;
            let col = self.utf16_col_for(&path, line, location.range.start.character as usize);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let item =
                PickerItem::new(name).with_detail(format!("{}:{}", path.display(), line + 1));
            items.push(item);
            targets.push(JumpTarget { path, line, col });
        }
        if items.is_empty() {
            self.set_message("No results");
            return;
        }
        self.picker_kind = PickerKind::Generic;
        self.picker_action = PickerAction::Locations(targets);
        self.picker.open(title, items);
    }

    /// `Shift+F12`: every reference to the symbol under the caret.
    fn show_references(&mut self) {
        match self.lsp.references(self.editor()) {
            Ok(locations) => self.show_locations("References", locations),
            Err(e) => self.set_error(format!("References: {e}")),
        }
    }

    /// `Ctrl+F12`: the implementation(s) of the symbol under the caret.
    fn goto_implementation(&mut self) {
        match self.lsp.implementation(self.editor()) {
            Ok(locations) if locations.len() == 1 => {
                let location = &locations[0];
                if let Some(path) = fast_text_lsp::uri_to_path(&location.uri) {
                    let line = location.range.start.line as usize;
                    let col =
                        self.utf16_col_for(&path, line, location.range.start.character as usize);
                    self.open_and_jump(&path, line, col);
                }
            }
            Ok(locations) => self.show_locations("Implementations", locations),
            Err(e) => self.set_error(format!("Implementation: {e}")),
        }
    }

    /// Runs a workspace-wide symbol search and shows the results.
    fn open_workspace_symbols(&mut self, query: &str) {
        match self.lsp.workspace_symbols(self.editor(), query) {
            Ok(symbols) => self.show_symbols("Workspace symbols", symbols),
            Err(e) => self.set_error(format!("Workspace symbols: {e}")),
        }
    }

    /// `Ctrl+Shift+M`: every diagnostic from every open buffer in one list.
    fn show_problems(&mut self) {
        let mut rows: Vec<(PathBuf, usize, usize, String, String)> = Vec::new();
        for index in 0..self.editors.len() {
            let Some(path) = self.editors[index].doc.path().map(Path::to_path_buf) else {
                continue;
            };
            for diag in self.lsp.diagnostics(&self.editors[index]) {
                let line = diag.range.start.line as usize;
                let col = self.utf16_col_for(&path, line, diag.range.start.character as usize);
                let badge = match diag.severity() {
                    Severity::Error => "E",
                    Severity::Warning => "W",
                    Severity::Information => "I",
                    Severity::Hint => "H",
                };
                rows.push((path.clone(), line, col, badge.to_string(), diag.message));
            }
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        if rows.is_empty() {
            self.set_message("No problems");
            return;
        }
        let count = rows.len();
        let mut items = Vec::new();
        let mut targets = Vec::new();
        for (path, line, col, badge, message) in rows {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            items.push(
                PickerItem::new(format!("{name}:{}", line + 1))
                    .with_badge(badge)
                    .with_detail(message),
            );
            targets.push(JumpTarget { path, line, col });
        }
        self.picker_kind = PickerKind::Generic;
        self.picker_action = PickerAction::Locations(targets);
        self.picker.open(format!("Problems ({count})"), items);
    }

    /// Converts an LSP UTF-16 column to a character column for `path`.
    fn utf16_col_for(&self, path: &Path, line: usize, utf16: usize) -> usize {
        if let Some(ed) = self
            .editors
            .iter()
            .find(|e| e.doc.path().is_some_and(|p| p == path))
        {
            if line < ed.doc.buffer().len_lines() {
                return utf16_to_char_col(&ed.doc.buffer().line_str(line), utf16);
            }
        }
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Some(text_line) = text.lines().nth(line) {
                return utf16_to_char_col(text_line, utf16);
            }
        }
        utf16
    }

    /// Applies a server workspace edit to every file it touches.
    fn apply_workspace_edit(&mut self, edit: &WorkspaceEdit) {
        let changes: Vec<(PathBuf, Vec<TextEdit>)> = edit
            .changes
            .iter()
            .filter_map(|(uri, edits)| fast_text_lsp::uri_to_path(uri).map(|p| (p, edits.clone())))
            .collect();
        let mut edits_applied = 0;
        let mut files = 0;
        for (path, edits) in changes {
            let target = self
                .editors
                .iter()
                .position(|e| e.doc.path().is_some_and(|p| p == path));
            let idx = match target {
                Some(i) => i,
                None => match Editor::open_or_new(path.clone()) {
                    Ok(e) => {
                        self.editors.push(e);
                        self.editors.len() - 1
                    }
                    Err(e) => {
                        self.set_error(format!("Cannot open {}: {e}", path.display()));
                        continue;
                    }
                },
            };
            let doc = &mut self.editors[idx].doc;
            let ranges: Vec<(usize, usize, String)> = edits
                .iter()
                .map(|te| {
                    let (s, e) = lsp_range_to_chars(doc, &te.range);
                    (s, e, te.new_text.clone())
                })
                .collect();
            edits_applied += ranges.len();
            files += 1;
            doc.apply_edits(&ranges);
        }
        if files == 0 {
            self.set_message("Nothing to apply");
        } else {
            self.set_message(format!(
                "Applied {edits_applied} edit(s) in {files} file(s)"
            ));
        }
    }

    // --- Find in files -----------------------------------------------------

    /// Opens the find-in-files picker for `query`.
    fn open_find_in_files(&mut self, query: &str) {
        self.find_query = query.to_string();
        self.picker_kind = PickerKind::FindInFiles;
        self.picker
            .open(format!("Find in files: {query}"), Vec::new());
        self.refresh_find_in_files();
    }

    /// Re-detects the repository after the workspace folder changed.
    pub fn detect_vcs(&mut self) {
        let root = self.sidebar.root().to_path_buf();
        self.vcs.detect(&root);
        self.invalidate_vcs_bases();
    }

    /// Re-reads the head label and working-copy status, dropping cached
    /// baselines when HEAD moved.
    pub fn refresh_vcs(&mut self) {
        let head = self.vcs.head.clone();
        self.vcs.refresh();
        if self.vcs.head != head {
            self.invalidate_vcs_bases();
        }
    }

    fn invalidate_vcs_bases(&mut self) {
        for ed in &mut self.editors {
            ed.clear_vcs_base();
        }
    }

    /// Moves the caret to the next or previous changed hunk.
    fn goto_hunk(&mut self, forward: bool) {
        let line = self.editor().doc.cursor_position().line;
        let hunks = self.editor().vcs_hunks().to_vec();
        if hunks.is_empty() {
            self.set_message("No version-control changes in this buffer");
            return;
        }
        let target = if forward {
            hunks
                .iter()
                .find(|h| h.start > line)
                .or_else(|| hunks.first())
        } else {
            hunks
                .iter()
                .rev()
                .find(|h| h.start < line)
                .or_else(|| hunks.last())
        };
        if let Some(hunk) = target.copied() {
            let line = hunk
                .start
                .min(self.editor().doc.buffer().len_lines().saturating_sub(1));
            let at = self.editor().doc.index_of(Position::new(line, 0));
            self.editor_mut().doc.set_cursor(at);
        }
    }

    /// Reverts the hunk under the caret to the committed baseline.
    fn revert_hunk(&mut self) {
        let line = self.editor().doc.cursor_position().line;
        match self.editor_mut().revert_hunk_at(line) {
            Some(hunk) => {
                self.refresh_vcs();
                self.set_message(format!(
                    "Reverted lines {}-{}",
                    hunk.start + 1,
                    hunk.end.max(hunk.start + 1)
                ));
            }
            None => self.set_message("No change under the caret"),
        }
    }

    /// Shows the commit log in the picker.
    fn show_vcs_log(&mut self) {
        let Some(provider) = self.vcs.provider.as_deref() else {
            self.set_error("No version-control repository here");
            return;
        };
        let name = provider.name();
        let commits = match provider.log(50) {
            Ok(commits) => commits,
            Err(e) => {
                self.set_error(format!("{name} log failed: {e}"));
                return;
            }
        };
        if commits.is_empty() {
            self.set_message("No commits");
            return;
        }
        let items: Vec<PickerItem> = commits
            .iter()
            .map(|commit| {
                let detail = match (commit.author.is_empty(), commit.when.is_empty()) {
                    (false, false) => format!("{} · {}", commit.author, commit.when),
                    (false, true) => commit.author.clone(),
                    (true, false) => commit.when.clone(),
                    _ => String::new(),
                };
                let mut item = PickerItem::new(format!("{} {}", commit.id, commit.summary));
                if !detail.is_empty() {
                    item = item.with_detail(detail);
                }
                item
            })
            .collect();
        self.picker_kind = PickerKind::Generic;
        self.picker_action = PickerAction::None;
        self.picker.open(format!("{name} log"), items);
    }

    /// Asks for a commit message.
    fn request_commit(&mut self) {
        if self.vcs.provider.is_none() {
            self.set_error("No version-control repository here");
            return;
        }
        self.prompt = Prompt::CommitMessage {
            input: String::new(),
        };
    }

    /// Commits the working copy through the provider.
    fn commit_changes(&mut self, message: &str) {
        if message.trim().is_empty() {
            self.set_error("Commit needs a message");
            return;
        }
        let result = match self.vcs.provider.as_deref() {
            Some(provider) => provider.commit(message.trim()),
            None => Err("No version-control repository here".to_string()),
        };
        match result {
            Ok(text) => {
                self.console_visible = true;
                self.console_output.push("── commit ──".to_string());
                for line in text.lines() {
                    self.console_output.push(line.to_string());
                }
                self.refresh_vcs();
                self.set_message("Committed");
            }
            Err(e) => self.set_error(e),
        }
    }

    /// Polls the repository and recomputes in-memory gutter marks once a tick.
    fn poll_vcs(&mut self) {
        if self.last_vcs_refresh.elapsed() >= Duration::from_secs(2) {
            self.last_vcs_refresh = Instant::now();
            self.refresh_vcs();
        }
        let provider = self.vcs.provider.as_deref();
        for ed in &mut self.editors {
            ed.ensure_vcs_base(provider);
            ed.refresh_vcs_marks();
        }
    }

    /// Lists the working-copy status (Git or jj) in the terminal panel.
    fn show_vcs_status(&mut self) {
        let Some(provider) = self.vcs.provider.as_deref() else {
            self.set_error("No version-control repository here");
            return;
        };
        let name = provider.name();
        let head = provider.head_label().unwrap_or_default();
        match provider.status() {
            Ok(entries) => {
                self.console_visible = true;
                self.console_output
                    .push(format!("── {name} status ({head}) ──"));
                if entries.is_empty() {
                    self.console_output.push("(clean)".to_string());
                }
                for (path, status) in entries {
                    self.console_output
                        .push(format!(" {} {}", status.badge(), path.display()));
                }
                self.set_message(format!("{name} status"));
            }
            Err(e) => self.set_error(format!("{name} status failed: {e}")),
        }
    }

    fn show_git_diff_file(&mut self) {
        let Some(path) = self.editor().doc.path().map(PathBuf::from) else {
            self.set_error("Buffer has no file");
            return;
        };
        let new_text = self.editor().doc.text();
        let (old_text, note) = match git_baseline(&path) {
            Ok(pair) => pair,
            Err(reason) => {
                self.set_error(reason);
                return;
            }
        };
        let rows = crate::diff::diff_rows(&old_text, &new_text);
        let added = rows
            .iter()
            .filter(|r| {
                matches!(
                    r.tag,
                    crate::diff::LineTag::Added | crate::diff::LineTag::Modified
                )
            })
            .count();
        let removed = rows
            .iter()
            .filter(|r| {
                matches!(
                    r.tag,
                    crate::diff::LineTag::Removed | crate::diff::LineTag::Modified
                )
            })
            .count();
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        self.diff = Some(crate::diff::DiffView {
            path,
            title,
            rows,
            mode: crate::diff::DiffMode::Unified,
            ratio: 0.5,
            scroll: 0,
            added,
            removed,
            note,
        });
    }

    /// Handles keys while the diff popup is open.
    fn handle_diff_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(view) = self.diff.as_mut() else {
            return true;
        };
        let page = self.viewport_rows.max(1) as usize;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.diff = None;
            }
            KeyCode::Tab => view.mode = view.mode.toggled(),
            KeyCode::Char('[') => view.ratio = (view.ratio - 0.05).max(0.2),
            KeyCode::Char(']') => view.ratio = (view.ratio + 0.05).min(0.8),
            KeyCode::Up | KeyCode::Char('k') => view.scroll = view.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => view.scroll = view.scroll.saturating_add(1),
            KeyCode::PageUp => view.scroll = view.scroll.saturating_sub(page),
            KeyCode::PageDown => view.scroll = view.scroll.saturating_add(page),
            KeyCode::Home => view.scroll = 0,
            KeyCode::End => view.scroll = view.rows.len(),
            KeyCode::Left if ctrl => view.ratio = (view.ratio - 0.05).max(0.2),
            KeyCode::Right if ctrl => view.ratio = (view.ratio + 0.05).min(0.8),
            _ => {}
        }
        let visible = self.viewport_rows.max(1) as usize;
        if let Some(view) = self.diff.as_mut() {
            view.clamp_scroll(visible);
        }
        true
    }

    fn toggle_focus_mode(&mut self) {
        self.focus_mode = !self.focus_mode;
        if self.focus_mode {
            self.sidebar.hide();
            self.console_visible = false;
            self.set_message("Focus mode on");
        } else {
            self.set_message("Focus mode off");
        }
    }

    fn toggle_spell_check(&mut self) {
        self.spell_check = !self.spell_check;
        let state = if self.spell_check { "on" } else { "off" };
        self.set_message(format!("Spell check {state}"));
    }

    // --- Code folding ------------------------------------------------------

    /// Toggles the fold at the caret (`Alt+Z`).
    fn toggle_fold(&mut self) {
        let ed = self.editor_mut();
        let before = ed.is_fold_start(ed.doc.cursor_position().line);
        ed.toggle_fold();
        let state = if before { "Unfolded" } else { "Folded" };
        self.set_message(state);
    }

    /// Folds every top-level block (`Alt+Shift+Z`).
    fn fold_all(&mut self) {
        self.editor_mut().fold_all();
        self.set_message("Folded all blocks");
    }

    /// Expands every fold (`Alt+Shift+X`).
    fn unfold_all(&mut self) {
        self.editor_mut().unfold_all();
        self.set_message("Unfolded all blocks");
    }

    /// Keeps vertical caret motion from landing inside a collapsed fold.
    fn fold_adjust_vertical(&mut self, down: bool, extend: bool) {
        let ed = self.editor_mut();
        if extend {
            // Selections can legitimately end anywhere; step until the moving
            // end reaches a visible line.
            let n = ed.doc.buffer().len_lines().max(1);
            for _ in 0..n {
                if !ed.is_hidden(ed.doc.cursor_position().line) {
                    break;
                }
                if down {
                    ed.doc.move_down(true);
                } else {
                    ed.doc.move_up(true);
                }
            }
            return;
        }
        let pos = ed.doc.cursor_position();
        if !ed.is_hidden(pos.line) {
            return;
        }
        let target = if down {
            ed.next_visible_line(pos.line)
        } else {
            ed.fold_containing(pos.line)
                .map(|(start, _)| start)
                .unwrap_or(pos.line)
        };
        let col = pos.col.min(ed.doc.buffer().line_len_chars(target));
        let at = ed.doc.index_of(Position::new(target, col));
        ed.doc.set_cursor(at);
    }

    /// Re-runs the search and refreshes the open picker.
    fn refresh_find_in_files(&mut self) {
        let root = self.sidebar.root().to_path_buf();
        self.find_results = find_in_files::find(&root, &self.find_query, self.find_case_sensitive);
        self.apply_find_items();
    }

    /// Rebuilds the picker rows from the cached results.
    fn apply_find_items(&mut self) {
        let root = self.sidebar.root().to_path_buf();
        let items: Vec<PickerItem> = self
            .find_results
            .iter()
            .map(|m| {
                let rel = m.path.strip_prefix(&root).unwrap_or(&m.path);
                PickerItem::new(m.text.trim_start().to_string()).with_detail(format!(
                    "{}:{}",
                    rel.display(),
                    m.line + 1
                ))
            })
            .collect();
        let targets: Vec<JumpTarget> = self
            .find_results
            .iter()
            .map(|m| JumpTarget {
                path: m.path.clone(),
                line: m.line,
                col: m.col,
            })
            .collect();
        let count = targets.len();
        self.picker
            .set_title(format!("Find in files: {}", self.find_query));
        self.picker.set_items(items);
        let case = if self.find_case_sensitive {
            "case-sensitive"
        } else {
            "case-insensitive"
        };
        self.picker
            .set_footer(format!("{count} match(es) · {case} · Tab toggles case"));
        self.picker_action = PickerAction::Locations(targets);
    }

    // --- Picker ------------------------------------------------------------

    /// Routes a key to the open picker.
    fn handle_picker_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.picker_kind == PickerKind::FindInFiles {
            match key.code {
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.find_query.push(c);
                    self.refresh_find_in_files();
                    return true;
                }
                KeyCode::Backspace => {
                    self.find_query.pop();
                    self.refresh_find_in_files();
                    return true;
                }
                KeyCode::Tab => {
                    self.find_case_sensitive = !self.find_case_sensitive;
                    self.refresh_find_in_files();
                    return true;
                }
                _ => {}
            }
        }
        match self.picker.handle_key(key) {
            PickerOutcome::Close => self.close_picker(),
            PickerOutcome::Handled => {}
            PickerOutcome::Chosen(index) => {
                // Keep the action alive until the row has been chosen.
                self.picker.close();
                self.picker_kind = PickerKind::Generic;
                self.choose_picker_row(index);
                self.picker_action = PickerAction::None;
            }
        }
        true
    }

    fn close_picker(&mut self) {
        self.picker.close();
        self.picker_action = PickerAction::None;
        self.picker_kind = PickerKind::Generic;
    }

    /// Acts on the chosen picker row.
    fn choose_picker_row(&mut self, index: usize) {
        match &self.picker_action {
            PickerAction::None => {}
            PickerAction::Locations(targets) => {
                if let Some(target) = targets.get(index).cloned() {
                    self.open_and_jump(&target.path, target.line, target.col);
                }
            }
            PickerAction::Edits(edits) => {
                if let Some(edit) = edits.get(index).cloned() {
                    self.apply_workspace_edit(&edit);
                }
            }
        }
    }

    /// Opens `path` (if needed) and places the caret at `(line, col)`.
    pub fn open_and_jump(&mut self, path: &Path, line: usize, col: usize) {
        let target = self
            .editors
            .iter()
            .position(|e| e.doc.path().is_some_and(|p| p == path));
        let idx = match target {
            Some(i) => i,
            None => match Editor::open_or_new(path.to_path_buf()) {
                Ok(e) => {
                    self.editors.push(e);
                    self.editors.len() - 1
                }
                Err(e) => {
                    self.set_error(format!("Cannot open {}: {e}", path.display()));
                    return;
                }
            },
        };
        self.active = idx;
        let ed = &mut self.editors[idx];
        let line = line.min(ed.doc.buffer().len_lines().saturating_sub(1));
        let index = ed.doc.index_of(Position::new(line, col));
        ed.doc.set_cursor(index);
    }

    fn set_message(&mut self, msg: impl Into<String>) {
        self.message = Some(msg.into());
        self.is_error = false;
    }

    fn set_error(&mut self, msg: impl Into<String>) {
        self.message = Some(msg.into());
        self.is_error = true;
    }

    /// Switches between the dark and light palettes.
    pub fn toggle_theme(&mut self) {
        let next = if self.dark_theme { "light" } else { "dark" };
        self.apply_theme_name(next);
    }

    /// Resolves a theme name to a theme, its canonical name, and whether it is
    /// dark. User themes override built-ins of the same name; plugin-defined
    /// themes are the final fallback.
    pub fn resolve_theme(&self, name: &str) -> Option<(Theme, String, bool)> {
        let trimmed = name.trim();
        let wanted = normalize_name(trimmed);
        if let Some(theme) = self
            .user_themes
            .iter()
            .find(|candidate| normalize_name(&candidate.name) == wanted)
        {
            let dark = theme.dark;
            let name = theme.name.clone();
            return Some((theme.clone(), name, dark));
        }
        if let Some(theme) = Theme::by_name(trimmed) {
            let canonical = Theme::canonical_name(trimmed).unwrap_or("dark").to_string();
            let dark = Theme::is_dark(&canonical);
            return Some((theme, canonical, dark));
        }
        for (candidate, colors) in self.scripts.themes() {
            if normalize_name(&candidate) == wanted {
                let (theme, _) = Theme::from_colors(&colors);
                let dark = is_dark_color(theme.background);
                return Some((theme, candidate, dark));
            }
        }
        None
    }

    /// Applies a theme by name, reporting it in the status bar. Returns false
    /// (leaving the current theme alone) when the name is unknown.
    pub fn apply_theme_name(&mut self, name: &str) -> bool {
        match self.resolve_theme(name) {
            Some((theme, canonical, dark)) => {
                self.theme = theme;
                self.theme_name = canonical.clone();
                self.dark_theme = dark;
                self.set_message(format!("Theme: {canonical}"));
                true
            }
            None => false,
        }
    }

    /// Every switchable theme title, with user overrides replacing built-ins
    /// of the same name and plugin themes last.
    pub fn theme_titles(&self) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut titles = Vec::new();
        for theme in &self.user_themes {
            if seen.insert(normalize_name(&theme.name)) {
                titles.push(format!("Theme: {}", theme.name));
            }
        }
        for name in Theme::names() {
            if seen.insert(normalize_name(name)) {
                titles.push(format!("Theme: {}", theme_display_name(name)));
            }
        }
        for name in self.scripts.theme_names() {
            if seen.insert(normalize_name(&name)) {
                titles.push(format!("Theme: {name}"));
            }
        }
        titles
    }

    /// Console shell choices for the current platform, shown in the palette.
    pub fn console_shell_titles(&self) -> Vec<String> {
        if cfg!(target_os = "windows") {
            vec![
                "Console shell: Default (Windows)".to_string(),
                "Console shell: Command Prompt (cmd)".to_string(),
                "Console shell: Windows PowerShell".to_string(),
                "Console shell: PowerShell 7 (pwsh)".to_string(),
            ]
        } else if cfg!(target_os = "macos") {
            vec![
                "Console shell: Default (macOS, $SHELL)".to_string(),
                "Console shell: zsh".to_string(),
                "Console shell: bash".to_string(),
                "Console shell: fish".to_string(),
            ]
        } else {
            vec![
                "Console shell: Default (Linux, $SHELL)".to_string(),
                "Console shell: bash".to_string(),
                "Console shell: zsh".to_string(),
                "Console shell: fish".to_string(),
                "Console shell: sh".to_string(),
            ]
        }
    }

    /// Applies and persists a console shell choice for the current platform.
    pub fn set_console_shell(&mut self, shell: &str) {
        let shell = crate::config::normalize_console_shell(shell);
        let path = self.config_path.clone().or_else(Config::path);
        let key = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "macos"
        } else {
            "linux"
        };
        match Config::set_setting_in_file(path.clone(), "console", key, &shell) {
            Ok(saved) => {
                self.config_path = Some(saved);
                if cfg!(target_os = "windows") {
                    self.console_shell_windows = shell.clone();
                } else if cfg!(target_os = "macos") {
                    self.console_shell_macos = shell.clone();
                } else {
                    self.console_shell_linux = shell.clone();
                }
                self.shell = None;
                self.terminal_error = None;
                self.set_message(format!(
                    "Console shell set to {shell} (applies when the terminal opens)"
                ));
            }
            Err(error) => self.set_error(format!("Cannot save console shell: {error}")),
        }
    }

    // --- Buffer management -------------------------------------------------

    fn new_buffer(&mut self) {
        let old = self.active;
        self.editors.push(Editor::from_text("", LanguageId::Plain));
        self.active = self.editors.len() - 1;
        if self.panes.contains(old) {
            self.panes.replace(old, self.active);
        } else {
            self.panes = PaneLayout::Leaf(self.active);
        }
        self.set_message("New buffer");
    }

    /// Writes an undo snapshot for every named buffer.
    pub fn persist_undo(&mut self) {
        for editor in &self.editors {
            if editor.doc.path().is_some() {
                let _ = fast_text_core::undo::save(&editor.doc);
            }
        }
        self.last_persist = Instant::now();
    }

    /// Writes snapshots at most every few seconds while editing, so a killed
    /// terminal loses at most that much history.
    fn autosave_undo(&mut self) {
        if self.last_persist.elapsed() >= Duration::from_secs(5)
            && self.editors.iter().any(|e| e.doc.is_dirty())
        {
            self.persist_undo();
        }
    }

    /// Opens an empty buffer in a new pane beside the active one.
    pub fn split_active(&mut self, direction: SplitDirection) {
        if !self.panes.contains(self.active) {
            self.panes = PaneLayout::Leaf(self.active);
        }
        let new_index = self.editors.len();
        self.editors.push(Editor::from_text("", LanguageId::Plain));
        self.panes.split(self.active, new_index, direction);
        self.active = new_index;
        self.set_message(format!(
            "Split {} pane (Ctrl+arrows focus, Ctrl+W closes)",
            match direction {
                SplitDirection::Horizontal => "right",
                SplitDirection::Vertical => "down",
            }
        ));
    }

    /// Moves focus to the next or previous pane in reading order.
    pub fn focus_pane(&mut self, delta: isize) {
        let next = if delta < 0 {
            self.panes.previous_leaf(self.active)
        } else {
            self.panes.next_leaf(self.active)
        };
        if let Some(index) = next {
            if index != self.active {
                self.active = index;
                self.set_message(format!("Pane: {}", self.editor().title()));
            }
        }
    }

    fn close_buffer(&mut self) {
        // Never throw away unsaved work on a single key press: the first press
        // arms the close, a second one (without edits in between) discards.
        if self.editor().doc.is_dirty() && !self.close_armed_matches(self.active) {
            self.arm_close(self.active);
            return;
        }
        self.close_armed = None;
        if self.editors.len() == 1 {
            self.editor_mut().doc = Document::new();
            self.editor_mut().language = LanguageId::Plain;
            self.editor_mut().scroll_line = 0;
            self.editor_mut().scroll_col = 0;
            self.set_message("Cleared buffer");
            return;
        }
        let closed = self.active;
        // In a single pane the remaining buffers are still tabs; keep the old
        // "focus the next tab" behaviour instead of resetting to the first.
        let multi_pane = self.panes.leaves().len() > 1;
        let mut focus = multi_pane.then(|| self.panes.remove(closed)).flatten();
        let removed = self.editors.remove(closed);
        if multi_pane {
            self.panes.shift_after(closed);
        }
        if self.panes.is_empty() {
            self.panes = PaneLayout::Leaf(0);
        }
        focus = focus.map(|index| if index > closed { index - 1 } else { index });
        self.active = focus.unwrap_or(closed).min(self.editors.len() - 1);
        if let Some(path) = removed.doc.path() {
            if removed.doc.is_dirty() {
                let _ = fast_text_core::undo::save(&removed.doc);
            } else {
                let _ = fast_text_core::undo::clear(path);
            }
        }
        if removed.doc.is_dirty() {
            self.set_message(format!(
                "Closed {} (unsaved changes discarded)",
                removed.title()
            ));
        } else {
            self.set_message(format!("Closed {}", removed.title()));
        }
        if self.active >= self.editors.len() {
            self.active = self.editors.len() - 1;
        }
    }

    fn open_path(&mut self, path: PathBuf) {
        // If already open, switch to it.
        if let Some(idx) = self
            .editors
            .iter()
            .position(|e| e.doc.path() == Some(path.as_path()))
        {
            let old = self.active;
            self.active = idx;
            if !self.panes.contains(idx) {
                self.panes.replace(old, idx);
            }
            self.run_buffer_hooks("on_buffer_open");
            return;
        }
        match Editor::open_or_new(path.clone()) {
            Ok(e) => {
                let old = self.active;
                self.editors.push(e);
                self.active = self.editors.len() - 1;
                if self.panes.contains(old) {
                    self.panes.replace(old, self.active);
                } else {
                    self.panes = PaneLayout::Leaf(self.active);
                }
                if path.exists() {
                    self.set_message(format!("Opened {}", path.display()));
                } else {
                    self.set_message(format!("New file {}", path.display()));
                }
                self.run_buffer_hooks("on_buffer_open");
            }
            Err(err) => self.set_error(format!("Cannot open {}: {err}", path.display())),
        }
    }

    // --- Explorer sidebar --------------------------------------------------

    /// Handles `Ctrl+B`: show and focus, focus, or hide the explorer.
    fn toggle_sidebar(&mut self) {
        if !self.sidebar.visible() {
            self.sidebar.show();
            self.set_message(format!("Explorer: {}", self.sidebar.title()));
        } else if self.sidebar.focused() {
            self.sidebar.hide();
            self.message = None;
        } else {
            self.sidebar.focus();
            self.message = None;
        }
    }

    /// Points the explorer at `input`: a folder, or a file inside one.
    fn open_folder(&mut self, input: &str) {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return;
        }
        let path = PathBuf::from(trimmed);
        let dir = if path.is_dir() {
            canonical(&path)
        } else if path.is_file() {
            let parent = path
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            canonical(parent)
        } else {
            self.set_error(format!("No such folder: {trimmed}"));
            return;
        };
        self.sidebar.set_root(dir);
        self.sidebar.show();
        self.detect_vcs();
        let title = self.sidebar.title();
        self.set_message(format!("Explorer: {title}"));
    }

    /// Opens the prompt that installs a plugin file.
    fn ask_install_plugin(&mut self) {
        self.plugin_manager.close();
        self.prompt = Prompt::InstallPlugin {
            input: String::new(),
        };
    }

    /// Copies a plugin file into the user plugin directory and reloads.
    fn install_plugin(&mut self, input: &str) {
        if input.is_empty() {
            return;
        }
        let source = PathBuf::from(input);
        if !source.is_file() {
            self.set_error(format!("Not a file: {input}"));
            return;
        }
        let Some(dir) = self.plugin_manager.primary_dir().map(Path::to_path_buf) else {
            self.set_error("No plugin directory configured".to_string());
            return;
        };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.set_error(format!("Cannot create {}: {e}", dir.display()));
            return;
        }
        let Some(name) = source.file_name() else {
            self.set_error(format!("Bad path: {input}"));
            return;
        };
        let dest = dir.join(name);
        match std::fs::copy(&source, &dest) {
            Ok(_) => {
                self.plugin_manager.rescan();
                self.reload_plugins();
                self.set_message(format!("Installed {}", name.to_string_lossy()));
            }
            Err(e) => self.set_error(format!("Install failed: {e}")),
        }
    }

    /// Routes a key press to the explorer while it holds focus.
    fn handle_sidebar_key(&mut self, key: KeyEvent) -> bool {
        match self.sidebar.handle_key(key) {
            SidebarAction::None => {}
            SidebarAction::Open(path) => {
                self.open_path(path);
                self.sidebar.unfocus();
            }
            SidebarAction::Unfocus => self.sidebar.unfocus(),
        }
        true
    }

    // --- Plugin manager ----------------------------------------------------

    /// Opens the plugin manager overlay.
    fn open_plugin_manager(&mut self) {
        self.plugin_manager.open();
    }

    /// Routes a key to the plugin manager while it is open.
    fn handle_plugin_manager_key(&mut self, key: KeyEvent) -> bool {
        match self.plugin_manager.handle_key(key) {
            ManagerAction::Reload => self.reload_plugins(),
            ManagerAction::Install => self.ask_install_plugin(),
            ManagerAction::Close => self.plugin_manager.close(),
            ManagerAction::None => {}
        }
        true
    }

    /// Rebuilds the plugin hosts from the manager's enabled set.
    fn reload_plugins(&mut self) {
        let (plugins, scripts) = self.plugin_manager.build_hosts();
        self.plugins = plugins;
        self.scripts = scripts;
        self.plugin_load_failures = self.plugin_manager.load_failures();
        if let Some(notice) = self.plugin_manager.take_notice() {
            self.set_message(notice);
            return;
        }
        let on = self.plugin_manager.enabled_count();
        let total = self.plugin_manager.installed().len();
        self.set_message(format!("Plugins: {on}/{total} enabled"));
    }

    /// Sets the cursor shape from a built-in command or keybinding.
    fn set_cursor_style_builtin(&mut self, style: CursorStyle) {
        self.cursor_style = style;
        self.set_message(format!("Cursor style: {}", style.name()));
    }

    // --- Tabs --------------------------------------------------------------

    /// Shows `idx` in the focused pane, replacing the current pane leaf when needed.
    fn show_editor(&mut self, idx: usize) {
        if idx >= self.editors.len() {
            return;
        }
        let old = self.active;
        self.active = idx;
        if !self.panes.contains(idx) {
            if self.panes.contains(old) {
                self.panes.replace(old, idx);
            } else {
                self.panes = PaneLayout::Leaf(idx);
            }
        }
        self.refresh_vcs();
    }

    /// Switches to the next open tab.
    fn next_tab(&mut self) {
        if self.editors.len() > 1 {
            let idx = (self.active + 1) % self.editors.len();
            self.show_editor(idx);
        }
    }

    /// Switches to the previous open tab.
    fn prev_tab(&mut self) {
        let count = self.editors.len();
        if count > 1 {
            let idx = (self.active + count - 1) % count;
            self.show_editor(idx);
        }
    }

    /// Switches to the tab at `index`, if it exists.
    fn activate_tab(&mut self, index: usize) {
        self.close_armed = None;
        self.show_editor(index);
    }

    /// Whether `index` is armed for discarding and has not been edited since.
    fn close_armed_matches(&self, index: usize) -> bool {
        let revision = self.editors.get(index).map(|e| e.doc.buffer().revision());
        matches!(
            (self.close_armed, revision),
            (Some((armed, rev)), Some(now)) if armed == index && rev == now
        )
    }

    /// Arms a dirty buffer for the second close press.
    fn arm_close(&mut self, index: usize) {
        let revision = self.editors[index].doc.buffer().revision();
        let title = self.editors[index].title();
        self.close_armed = Some((index, revision));
        self.set_message(format!(
            "{title} has unsaved changes - close again to discard, or save first"
        ));
    }

    /// Closes the tab at `index`, if it exists.
    fn close_buffer_at(&mut self, index: usize) {
        if index < self.editors.len() {
            self.active = index;
            self.close_buffer();
        }
    }

    // --- Mouse -------------------------------------------------------------

    /// Handles one mouse event, returning true when the UI should redraw.
    pub fn handle_mouse(&mut self, event: MouseEvent) -> bool {
        match event.kind {
            MouseEventKind::Down(MouseButton::Left)
                if self.console_contains(event.column, event.row) =>
            {
                if let Some(area) = self.console_area {
                    if area.width > 1 && event.column == area.x + area.width - 1 {
                        self.scroll_terminal_to_row(area, event.row);
                    }
                }
                true
            }
            MouseEventKind::Drag(MouseButton::Left)
                if self.console_contains(event.column, event.row) =>
            {
                if let Some(area) = self.console_area {
                    if area.width > 1 && event.column == area.x + area.width - 1 {
                        self.scroll_terminal_to_row(area, event.row);
                    }
                }
                true
            }
            MouseEventKind::ScrollUp if self.console_contains(event.column, event.row) => {
                self.scroll_terminal(-3);
                true
            }
            MouseEventKind::ScrollDown if self.console_contains(event.column, event.row) => {
                self.scroll_terminal(3);
                true
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.click(event.column, event.row, event.modifiers)
            }
            MouseEventKind::Drag(MouseButton::Left) => self.drag(event.column, event.row),
            MouseEventKind::Up(MouseButton::Left) => {
                self.mouse_drag = None;
                true
            }
            MouseEventKind::ScrollUp if self.picker.is_open() => {
                self.picker
                    .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
                true
            }
            MouseEventKind::ScrollDown if self.picker.is_open() => {
                self.picker
                    .handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
                true
            }
            MouseEventKind::ScrollUp if self.plugin_manager.is_open() => {
                self.plugin_manager.scroll_by(-3);
                true
            }
            MouseEventKind::ScrollDown if self.plugin_manager.is_open() => {
                self.plugin_manager.scroll_by(3);
                true
            }
            MouseEventKind::ScrollUp
                if self.sidebar.visible() && self.sidebar.contains(event.column, event.row) =>
            {
                self.sidebar.scroll_by(-3);
                true
            }
            MouseEventKind::ScrollDown
                if self.sidebar.visible() && self.sidebar.contains(event.column, event.row) =>
            {
                self.sidebar.scroll_by(3);
                true
            }
            MouseEventKind::ScrollUp => self.scroll_editor_at(event.column, event.row, -3, 0),
            MouseEventKind::ScrollDown => self.scroll_editor_at(event.column, event.row, 3, 0),
            MouseEventKind::ScrollLeft => self.scroll_editor_at(event.column, event.row, 0, -4),
            MouseEventKind::ScrollRight => self.scroll_editor_at(event.column, event.row, 0, 4),
            _ => false,
        }
    }

    /// Scrolls the pane under the mouse without moving its caret. The next key
    /// press clears the offset, so the caret is always reachable again.
    fn scroll_editor_at(&mut self, column: u16, row: u16, lines: isize, columns: isize) -> bool {
        let Some(index) = self
            .editor_hits
            .iter()
            .find(|hit| rect_contains(hit.area, column, row))
            .map(|hit| hit.editor)
        else {
            return false;
        };
        let Some(ed) = self.editors.get_mut(index) else {
            return false;
        };
        let max_line = ed.doc.buffer().len_lines().saturating_sub(1);
        ed.scroll_line = (ed.scroll_line as isize + lines).clamp(0, max_line as isize) as usize;
        ed.scroll_col = (ed.scroll_col as isize + columns).max(0) as usize;
        ed.free_scroll = true;
        true
    }

    /// Starts or extends a click-drag selection in the text area.
    fn drag(&mut self, column: u16, row: u16) -> bool {
        let Some(anchor) = self.mouse_drag else {
            return false;
        };
        let Some(index) = self.index_at_screen(column, row) else {
            return false;
        };
        let ed = self.editor_mut();
        ed.free_scroll = false;
        ed.doc.select(anchor, index);
        true
    }

    /// Converts a screen cell in any text pane to a buffer character index,
    /// focusing the pane that was clicked.
    fn index_at_screen(&mut self, column: u16, row: u16) -> Option<usize> {
        let (editor, area, line) = {
            let hit = self
                .editor_hits
                .iter()
                .find(|hit| rect_contains(hit.area, column, row))?;
            let line = hit.rows.iter().find(|(y, _)| *y == row).map(|(_, l)| *l)?;
            (hit.editor, hit.area, line)
        };
        self.active = editor;
        let gutter = crate::ui::gutter_width(self);
        let text_x = area.x + gutter;
        let ed = &self.editors[editor];
        let display = if column < text_x {
            0
        } else {
            ed.scroll_col + (column - text_x) as usize
        };
        let text = ed.doc.buffer().line_str(line);
        let col = char_col_at_display(&text, display);
        Some(ed.doc.index_of(Position::new(line, col)))
    }

    /// Handles a left click at a screen cell.
    fn click(&mut self, column: u16, row: u16, modifiers: KeyModifiers) -> bool {
        // The update dialog is modal: a click hits one of its buttons.
        if self.update.is_dialog_open() {
            if let Some(button) = self
                .update_hits
                .iter()
                .find(|(rect, _)| rect_contains(*rect, column, row))
                .map(|(_, button)| *button)
            {
                self.run_update_button(button);
            }
            return true;
        }
        // The picker is modal: a click selects, a second click activates.
        if self.picker.is_open() {
            if let Some(index) = self.picker.row_at(column, row) {
                if self.picker.selected() == index {
                    self.picker.close();
                    self.picker_kind = PickerKind::Generic;
                    self.choose_picker_row(index);
                    self.picker_action = PickerAction::None;
                } else {
                    self.picker.select_index(index);
                }
            }
            return true;
        }
        self.click_editor(column, row, modifiers)
    }

    fn click_editor(&mut self, column: u16, row: u16, modifiers: KeyModifiers) -> bool {
        // The Run button in the top bar.
        if rect_contains(self.run_hit, column, row) {
            self.run_active_file();
            return true;
        }
        // The plugin manager is modal: it takes every click while open.
        if self.plugin_manager.is_open() {
            if let Some(index) = self.plugin_manager.row_at(column, row) {
                if self.plugin_manager.list_selected() == index {
                    // A second click on the same row activates it: toggles an
                    // installed plugin, installs a catalog one.
                    if self.plugin_manager.activate(index) {
                        self.reload_plugins();
                    }
                } else {
                    self.plugin_manager.select(index);
                }
            }
            return true;
        }

        // Tab bar: a close box first, then the tab itself.
        if let Some(index) = self
            .tab_hits
            .iter()
            .find(|h| rect_contains(h.close, column, row))
            .map(|h| h.index)
        {
            self.close_buffer_at(index);
            return true;
        }
        if let Some(index) = self
            .tab_hits
            .iter()
            .find(|h| rect_contains(h.label, column, row))
            .map(|h| h.index)
        {
            self.activate_tab(index);
            return true;
        }

        // Explorer: click a row to select or open, or anywhere to focus it.
        if self.sidebar.visible() && self.sidebar.contains(column, row) {
            self.sidebar.focus();
            if let Some(index) = self.sidebar.row_at(column, row) {
                if let SidebarAction::Open(path) = self.sidebar.activate_index(index) {
                    self.open_path(path);
                }
            }
            return true;
        }
        // A click elsewhere hands focus back to the editor.
        if self.sidebar.focused() {
            self.sidebar.unfocus();
        }
        // Text area: place the caret, or extend the selection with Shift.
        if let Some(index) = self.index_at_screen(column, row) {
            let ed = self.editor_mut();
            ed.free_scroll = false;
            if modifiers.contains(KeyModifiers::SHIFT) {
                let anchor = ed.doc.selection().anchor;
                ed.doc.select(anchor, index);
            } else {
                ed.doc.set_cursor(index);
                self.mouse_drag = Some(index);
            }
            return true;
        }
        false
    }

    // --- Saving ------------------------------------------------------------

    fn save(&mut self) {
        if self.editors[self.active].is_untitled() {
            self.prompt = Prompt::SaveAs {
                input: String::new(),
            };
            return;
        }
        match self.editors[self.active].doc.save() {
            Ok(()) => {
                self.close_armed = None;
                self.remember_disk_stamp(self.active);
                let _ = fast_text_core::undo::save(&self.editors[self.active].doc);
                let title = self.editors[self.active].title();
                self.set_message(format!("Saved {title}"));
                self.run_buffer_hooks("on_buffer_save");
            }
            Err(e) => self.set_error(format!("Save failed: {e}")),
        }
    }

    fn do_save_as(&mut self, path: String) {
        if path.trim().is_empty() {
            return;
        }
        let path = PathBuf::from(path);
        let saved = {
            let ed = &mut self.editors[self.active];
            match ed.doc.save_as(path.clone()) {
                Ok(()) => {
                    ed.language = LanguageId::from_path(&path.to_string_lossy());
                    let _ = fast_text_core::undo::save(&ed.doc);
                    Ok(())
                }
                Err(e) => Err(e),
            }
        };
        match saved {
            Ok(()) => {
                self.close_armed = None;
                self.remember_disk_stamp(self.active);
                self.set_message(format!("Saved {}", path.display()));
                self.run_buffer_hooks("on_buffer_save");
            }
            Err(e) => self.set_error(format!("Save failed: {e}")),
        }
    }

    // --- Search ------------------------------------------------------------

    fn search(&mut self, query: &str, direction: SearchDirection) {
        if query.is_empty() {
            return;
        }
        let case = self.last_search_case;
        let ed = &mut self.editors[self.active];
        match ed.doc.find(query, direction, case, true) {
            Some(_) => {
                self.message = None;
            }
            None => self.set_error(format!("Not found: {query}")),
        }
    }

    fn find_next(&mut self, direction: SearchDirection) {
        if let Some(q) = self.last_search.clone() {
            self.search(&q, direction);
        } else {
            self.prompt = Prompt::Find {
                input: String::new(),
            };
        }
    }

    // --- External file changes ---------------------------------------------

    /// Records the current on-disk stamp of the buffer at `index`, so a save
    /// is not mistaken for an external change.
    fn remember_disk_stamp(&mut self, index: usize) {
        let Some(path) = self.editors.get(index).and_then(|e| e.doc.path()) else {
            return;
        };
        if let Some(stamp) = disk_stamp(path) {
            self.disk_stamps.insert(path.to_path_buf(), stamp);
            self.external_changes.remove(path);
        }
    }

    /// Re-reads files that changed on disk (for example after OpenCode or a
    /// `git checkout` edited them). Clean buffers reload silently; dirty ones
    /// are only flagged so no unsaved work is lost.
    pub fn check_disk_changes(&mut self) {
        self.last_disk_check = Instant::now();
        for index in 0..self.editors.len() {
            let Some(path) = self.editors[index].doc.path().map(PathBuf::from) else {
                continue;
            };
            let Some(stamp) = disk_stamp(&path) else {
                continue;
            };
            match self.disk_stamps.get(&path) {
                None => {
                    self.disk_stamps.insert(path, stamp);
                }
                Some(previous) if *previous != stamp => {
                    self.disk_stamps.insert(path.clone(), stamp);
                    let dirty = self.editors[index].doc.is_dirty();
                    if dirty {
                        self.external_changes.insert(path.clone());
                        if index == self.active {
                            self.set_message(format!(
                                "{} changed on disk (Ctrl+R reloads)",
                                path.display()
                            ));
                        }
                    } else {
                        let reloaded = self.reload_editor(index);
                        if reloaded && index == self.active {
                            self.set_message(format!(
                                "Reloaded {} (changed on disk)",
                                path.display()
                            ));
                        }
                    }
                    if let Some(bridge) = self.bridge.as_ref() {
                        bridge.broadcast(
                            "file_changed",
                            json!({ "path": path.to_string_lossy(), "dirty": dirty }),
                        );
                    }
                }
                _ => {}
            }
        }
    }

    /// Re-reads one buffer from disk, keeping the caret where it was.
    fn reload_editor(&mut self, index: usize) -> bool {
        let Some(path) = self
            .editors
            .get(index)
            .and_then(|e| e.doc.path().map(PathBuf::from))
        else {
            return false;
        };
        match Document::from_file(&path) {
            Ok(doc) => {
                let ed = &mut self.editors[index];
                let cursor = ed.doc.cursor();
                let language = LanguageId::from_path(&path.to_string_lossy());
                ed.doc = doc;
                ed.language = language;
                // Line numbers may have shifted, so indentation folds from
                // the old text no longer make sense.
                ed.unfold_all();
                let max = ed.doc.buffer().len_chars();
                ed.doc.set_cursor(cursor.min(max));
                self.external_changes.remove(&path);
                true
            }
            Err(e) => {
                self.set_error(format!("Reload failed: {e}"));
                false
            }
        }
    }

    /// `Ctrl+R`: re-reads the active buffer, discarding unsaved edits.
    pub fn reload_active_from_disk(&mut self) {
        if self.editor().doc.path().is_none() {
            self.set_error("Buffer has no file to reload");
            return;
        }
        let dirty = self.editor().doc.is_dirty();
        if self.reload_editor(self.active) {
            if dirty {
                self.set_message("Reloaded from disk (unsaved changes discarded)");
            } else {
                self.set_message("Reloaded from disk");
            }
        }
    }

    // --- OpenCode integration ----------------------------------------------

    /// Starts the local bridge OpenCode connects to.
    pub fn start_bridge(&mut self) {
        if self.bridge.is_some() {
            let status = self.bridge_status();
            self.set_message(status);
            return;
        }
        match crate::bridge::BridgeHandle::start() {
            Ok(bridge) => {
                let message = format!(
                    "OpenCode bridge on 127.0.0.1:{} · {}",
                    bridge.port,
                    bridge.discovery_path().display()
                );
                self.bridge = Some(bridge);
                self.set_message(message);
            }
            Err(e) => self.set_error(e),
        }
    }

    /// Stops the bridge and removes its discovery file.
    pub fn stop_bridge(&mut self) {
        match self.bridge.take() {
            Some(mut bridge) => {
                bridge.stop();
                self.set_message("OpenCode bridge stopped");
            }
            None => self.set_message("OpenCode bridge is not running"),
        }
    }

    /// A one-line description of the bridge for the status bar.
    pub fn bridge_status(&self) -> String {
        match &self.bridge {
            Some(bridge) => format!(
                "OpenCode bridge: 127.0.0.1:{} · {}",
                bridge.port,
                bridge.discovery_path().display()
            ),
            None => "OpenCode bridge: stopped".to_string(),
        }
    }

    /// Answers bridge requests once per tick.
    fn poll_bridge(&mut self) {
        let mut requests = Vec::new();
        if let Some(bridge) = self.bridge.as_ref() {
            while let Some(request) = bridge.try_recv() {
                requests.push(request);
            }
        }
        for request in requests {
            let response = self.answer_bridge(&request.method, &request.params);
            let _ = request.reply.send(response);
        }
    }

    /// Executes one bridge method against the live editor.
    fn answer_bridge(&mut self, method: &str, params: &Value) -> Value {
        match method {
            "state" => {
                let include_text = params
                    .get("include_text")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let ed = self.editor();
                let position = ed.doc.cursor_position();
                let (start, end) = ed.doc.selection_range();
                let mut diagnostics = Vec::new();
                for line in 0..ed.doc.buffer().len_lines() {
                    if let Some(diag) = self.diagnostic_for_line(line) {
                        diagnostics.push(json!({
                            "line": line,
                            "severity": format!("{:?}", diag.severity()).to_ascii_lowercase(),
                            "message": diag.message,
                        }));
                    }
                }
                json!({
                    "file": ed.doc.path().map(|p| p.to_string_lossy().into_owned()),
                    "title": ed.title(),
                    "language": ed.language.name(),
                    "cursor": ed.doc.cursor(),
                    "line": position.line,
                    "col": position.col,
                    "selection": { "start": start, "end": end, "text": ed.doc.selected_text() },
                    "dirty": ed.doc.is_dirty(),
                    "doc_len": ed.doc.buffer().len_chars(),
                    "line_count": ed.doc.buffer().len_lines(),
                    "diagnostics": diagnostics,
                    "text": if include_text { Value::String(ed.doc.text()) } else { Value::Null },
                })
            }
            "buffers" => {
                let active = self.active;
                let buffers: Vec<Value> = self
                    .editors
                    .iter()
                    .enumerate()
                    .map(|(index, ed)| {
                        json!({
                            "index": index,
                            "file": ed.doc.path().map(|p| p.to_string_lossy().into_owned()),
                            "title": ed.title(),
                            "dirty": ed.doc.is_dirty(),
                            "active": index == active,
                        })
                    })
                    .collect();
                json!({ "buffers": buffers })
            }
            "open" => {
                let Some(path) = params.get("path").and_then(Value::as_str) else {
                    return json!({ "error": "open needs a `path`" });
                };
                self.open_path(PathBuf::from(path));
                json!({ "ok": true, "file": self.editor().doc.path().map(|p| p.to_string_lossy().into_owned()) })
            }
            "edit" => {
                let start = params.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
                let end = params
                    .get("end")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(start);
                let text = params.get("text").and_then(Value::as_str).unwrap_or("");
                let max = self.editor().doc.buffer().len_chars();
                let start = start.min(max);
                let end = end.clamp(start, max);
                let ed = self.editor_mut();
                if text.is_empty() {
                    ed.doc.delete_range(start, end);
                } else {
                    ed.doc.select(start, end);
                    ed.doc.insert_str(text);
                }
                ed.doc.collapse_selection();
                json!({ "ok": true, "cursor": ed.doc.cursor() })
            }
            "insert" => {
                let text = params.get("text").and_then(Value::as_str).unwrap_or("");
                let ed = self.editor_mut();
                ed.doc.collapse_selection();
                ed.doc.insert_str(text);
                json!({ "ok": true, "cursor": ed.doc.cursor() })
            }
            "select" => {
                let start = params.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
                let end = params
                    .get("end")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(start);
                let ed = self.editor_mut();
                let max = ed.doc.buffer().len_chars();
                ed.doc.select(start.min(max), end.min(max));
                json!({ "ok": true })
            }
            "goto" => {
                let line = params.get("line").and_then(Value::as_u64).unwrap_or(0) as usize;
                let col = params.get("col").and_then(Value::as_u64).unwrap_or(0) as usize;
                let ed = self.editor_mut();
                let line = line.min(ed.doc.buffer().len_lines().saturating_sub(1));
                let col = col.min(ed.doc.buffer().line_len_chars(line));
                let at = ed.doc.index_of(Position::new(line, col));
                ed.doc.set_cursor(at);
                json!({ "ok": true })
            }
            "save" => {
                if self.editor().doc.path().is_none() {
                    return json!({ "error": "the buffer has no file path" });
                }
                self.save();
                json!({ "ok": true })
            }
            "reload" => {
                self.reload_active_from_disk();
                json!({ "ok": true })
            }
            "message" => {
                if let Some(text) = params.get("text").and_then(Value::as_str) {
                    self.set_message(text.to_string());
                }
                json!({ "ok": true })
            }
            other => json!({ "error": format!("unsupported method `{other}`") }),
        }
    }

    /// Asks OpenCode to fix the selected code.
    pub fn opencode_fix_selection(&mut self) {
        if !self.editor().doc.has_selection() {
            self.set_error("Select the code to fix first");
            return;
        }
        let path = self
            .editor()
            .doc
            .path()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("untitled"));
        let language = self.editor().language.name().to_string();
        let selection = self.editor().doc.selected_text();
        let diagnostics = self.active_diagnostics();
        let prompt = crate::opencode::prompt(
            Task::FixSelection,
            &path,
            &language,
            &selection,
            &diagnostics,
        );
        self.run_opencode(&prompt);
    }

    /// Asks OpenCode to fix the active file.
    pub fn opencode_fix_file(&mut self) {
        let Some(path) = self.editor().doc.path().map(PathBuf::from) else {
            self.set_error("Save the buffer first: OpenCode needs a file to fix");
            return;
        };
        let language = self.editor().language.name().to_string();
        let diagnostics = self.active_diagnostics();
        let prompt = crate::opencode::prompt(Task::FixFile, &path, &language, "", &diagnostics);
        self.run_opencode(&prompt);
    }

    /// Asks OpenCode to explain and fix the active file's diagnostics.
    pub fn opencode_explain_diagnostics(&mut self) {
        let path = self
            .editor()
            .doc
            .path()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("untitled"));
        let language = self.editor().language.name().to_string();
        let diagnostics = self.active_diagnostics();
        let prompt =
            crate::opencode::prompt(Task::ExplainDiagnostics, &path, &language, "", &diagnostics);
        self.run_opencode(&prompt);
    }

    /// Diagnostics for the active buffer, as prompt lines.
    fn active_diagnostics(&self) -> Vec<DiagnosticLine> {
        let lines = self.editor().doc.buffer().len_lines();
        (0..lines)
            .filter_map(|line| {
                self.diagnostic_for_line(line).map(|diag| DiagnosticLine {
                    line: line + 1,
                    severity: format!("{:?}", diag.severity()).to_ascii_lowercase(),
                    message: diag.message.clone(),
                })
            })
            .collect()
    }

    /// Runs `opencode run <prompt>` in the workspace and shows its output.
    fn run_opencode(&mut self, prompt: &str) {
        if !crate::run::command_available("opencode") {
            self.set_error("opencode is not installed (see https://opencode.ai)");
            return;
        }
        let root = self.sidebar.root().to_path_buf();
        let args = crate::opencode::run_args(prompt);
        match crate::run::execute_program("opencode", &args, &root) {
            Ok(output) => {
                self.console_visible = true;
                self.console_output.push("── opencode run ──".to_string());
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    self.console_output.push(line.to_string());
                }
                for line in String::from_utf8_lossy(&output.stderr).lines() {
                    self.console_output.push(line.to_string());
                }
                self.terminal_scroll = 0;
                // OpenCode edits files directly; pick them up right away.
                self.check_disk_changes();
                if output.status.success() {
                    self.set_message("OpenCode finished");
                } else {
                    self.set_error(format!(
                        "opencode exited with code {}",
                        output.status.code().unwrap_or(-1)
                    ));
                }
            }
            Err(e) => self.set_error(format!("Cannot run opencode: {e}")),
        }
    }

    // --- Running the active file -------------------------------------------

    /// Runs the active buffer with its language's compiler or interpreter and
    /// shows the captured output in the terminal panel.
    ///
    /// TextWrite buffers (`.tw`/`.ft`) run inside the editor so their actions
    /// apply to the open document; everything else runs as a shell command.
    pub fn run_active_file(&mut self) {
        let Some(path) = self.editor().doc.path().map(PathBuf::from) else {
            self.set_error("Save the buffer first: Run needs a file on disk");
            return;
        };
        if self.editor().doc.is_dirty() {
            self.save();
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        if ext == "tw" || ext == "ft" {
            let ctx = self.plugin_context();
            match self.scripts.run_file(&path.to_string_lossy(), &ctx) {
                Ok(actions) => {
                    self.apply_actions(actions);
                    self.set_message(format!("Ran {}", path.display()));
                }
                Err(e) => self.set_error(format!("Run failed: {e}")),
            }
            return;
        }

        let Some(command) = crate::run::command_for(&path, self.sidebar.root()) else {
            self.set_error(format!("No run command for {}", path.display()));
            return;
        };
        self.execute_run_command(&command);
    }

    /// Runs a prepared command and shows its captured output in the terminal
    /// panel.
    fn execute_run_command(&mut self, command: &crate::run::RunCommand) {
        match crate::run::execute(command) {
            Ok(output) => {
                self.console_visible = true;
                self.console_output
                    .push(format!("── run: {} ──", command.line));
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    self.console_output.push(line.to_string());
                }
                for line in String::from_utf8_lossy(&output.stderr).lines() {
                    self.console_output.push(line.to_string());
                }
                let code = output.status.code().unwrap_or(-1);
                if !output.status.success() {
                    self.console_output.push(format!("(exit code: {code})"));
                }
                self.terminal_scroll = 0;
                if output.status.success() {
                    self.set_message(format!("Ran {}", command.label));
                } else {
                    self.set_error(format!("{} exited with code {code}", command.label));
                }
            }
            Err(e) => self.set_error(format!("Run failed: {e}")),
        }
    }

    /// Runs the project's build command (Cargo, Go, npm, Python, Make, CMake).
    pub fn run_project_build(&mut self) {
        self.run_project_task(crate::run::ProjectTask::Build);
    }

    /// Runs the project's test command.
    pub fn run_project_tests(&mut self) {
        self.run_project_task(crate::run::ProjectTask::Test);
    }

    fn run_project_task(&mut self, task: crate::run::ProjectTask) {
        let root = self.sidebar.root().to_path_buf();
        let Some(command) = crate::run::project_command(&root, task) else {
            self.set_error("No recognised project here (Cargo, Go, npm, Python, Make or CMake)");
            return;
        };
        self.execute_run_command(&command);
    }

    // --- Debugging ---------------------------------------------------------

    /// `F5`: starts a session for the active file, or continues/pauses the
    /// existing one.
    pub fn start_or_continue_debug(&mut self) {
        if let Some(session) = self.debug.as_mut() {
            if !session.is_terminated() {
                match session.phase {
                    Phase::Stopped => session.continue_(),
                    Phase::Running => session.pause(),
                    _ => {}
                }
                self.debug_ui.open = true;
                return;
            }
        }
        if self.debug.as_ref().is_some_and(DebugSession::is_terminated) {
            self.debug = None;
        }
        let Some(path) = self.editor().doc.path().map(PathBuf::from) else {
            self.set_error("Save the buffer first: Debug needs a file on disk");
            return;
        };
        let root = self.sidebar.root().to_path_buf();
        let Some(adapter) = crate::debug::resolve_adapter(&path, &self.debug_adapters).cloned()
        else {
            self.set_error(format!(
                "No debug adapter configured for {}",
                path.display()
            ));
            return;
        };
        match DebugSession::launch(&adapter, &path, &root, &self.breakpoints, false) {
            Ok(session) => {
                self.debug = Some(session);
                self.debug_ui = DebugUi {
                    open: true,
                    ..Default::default()
                };
                self.set_message(format!("Debug: starting {}", adapter.name));
            }
            Err(e) => self.set_error(e),
        }
    }

    /// `Shift+F5`: ends the session and closes the panel.
    pub fn stop_debug(&mut self) {
        if let Some(mut session) = self.debug.take() {
            session.disconnect();
            self.debug_ui.open = false;
            self.debug_ui.focus = false;
            self.set_message("Debug session stopped");
        }
    }

    /// `F9`: toggles a breakpoint on the caret line and tells the adapter.
    pub fn toggle_breakpoint(&mut self) {
        let Some(path) = self.editor().doc.path().map(canonical) else {
            self.set_error("Breakpoints need a file on disk");
            return;
        };
        let line = self.editor().doc.cursor_position().line;
        let now_set;
        {
            let entry = self.breakpoints.entry(path.clone()).or_default();
            if entry.contains(&line) {
                entry.remove(&line);
                now_set = false;
            } else {
                entry.insert(line);
                now_set = true;
            }
        }
        let lines = self.breakpoints.get(&path).cloned().unwrap_or_default();
        if lines.is_empty() {
            self.breakpoints.remove(&path);
        }
        if let Some(session) = self.debug.as_mut() {
            session.set_breakpoints(&path, lines);
        }
        self.set_message(format!(
            "Breakpoint {} at {}:{}",
            if now_set { "set" } else { "cleared" },
            path.display(),
            line + 1
        ));
    }

    /// Whether the buffer at `editor` has a breakpoint on `line`.
    pub fn breakpoint_at(&self, editor: usize, line: usize) -> bool {
        self.editors
            .get(editor)
            .and_then(|e| e.doc.path())
            .map(canonical)
            .and_then(|path| self.breakpoints.get(&path))
            .is_some_and(|lines| lines.contains(&line))
    }

    /// Applies a stepping/continuation method to the live session.
    fn debug_step(&mut self, step: fn(&mut DebugSession)) {
        if let Some(session) = self.debug.as_mut() {
            step(session);
            self.debug_ui.open = true;
        }
    }

    /// Drains adapter messages once per event-loop tick.
    fn poll_debug(&mut self) {
        let Some(session) = self.debug.as_mut() else {
            return;
        };
        let updates = session.poll();
        let stop_reason = session.stop_reason.clone();
        if updates.is_empty() {
            return;
        }
        for update in updates {
            match update {
                DebugUpdate::Output(text) => {
                    for line in text.lines() {
                        self.console_output.push(line.to_string());
                    }
                }
                DebugUpdate::SourceJump { path, line } => {
                    self.open_and_jump(&path, line, 0);
                }
                DebugUpdate::Stopped => {
                    self.debug_ui.open = true;
                    let reason = if stop_reason.is_empty() {
                        "stopped".to_string()
                    } else {
                        format!("paused: {stop_reason}")
                    };
                    self.set_message(reason);
                }
                DebugUpdate::Continued => self.set_message("Debug: running"),
                DebugUpdate::Terminated => self.set_message("Debug session ended"),
                DebugUpdate::Error(text) => self.set_error(text),
            }
        }
        self.clamp_debug_ui();
    }

    fn clamp_debug_ui(&mut self) {
        if let Some(session) = self.debug.as_ref() {
            self.debug_ui.clamp(session);
        }
    }

    fn debug_move(&mut self, delta: isize) {
        let section = self.debug_ui.section;
        let len = self
            .debug
            .as_ref()
            .map(|s| crate::debug::row_count(s, section))
            .unwrap_or(0);
        self.debug_ui.move_selection(section, delta, len);
    }

    /// Activates the selected row of the focused section.
    fn debug_activate(&mut self) {
        let section = self.debug_ui.section;
        let selected = self.debug_ui.selected(section);
        match section {
            Section::Threads => {
                if let Some(session) = self.debug.as_mut() {
                    session.select_thread(selected);
                }
            }
            Section::Stack => {
                if let Some(session) = self.debug.as_mut() {
                    session.select_frame(selected);
                    if let Some(DebugUpdate::SourceJump { path, line }) =
                        session.jump_to_selected_frame()
                    {
                        self.open_and_jump(&path, line, 0);
                    }
                }
            }
            Section::Variables => {
                if let Some(session) = self.debug.as_mut() {
                    session.toggle_variable(selected);
                }
            }
            Section::Watches => {
                if let Some(session) = self.debug.as_mut() {
                    session.evaluate_watches();
                }
            }
            Section::Registers => {}
            Section::Disassembly => {
                let jump = self.debug.as_ref().and_then(|session| {
                    let row = session.disassembly.get(selected)?;
                    let path = row.location.clone()?;
                    let line = row.line?;
                    Some((path, line))
                });
                if let Some((path, line)) = jump {
                    self.open_and_jump(&path, line.saturating_sub(1), 0);
                }
            }
        }
        self.clamp_debug_ui();
    }

    /// Keys while the debug panel has focus.
    fn handle_debug_key(&mut self, key: KeyEvent) -> bool {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.debug_ui.focus = false,
            KeyCode::Tab if shift => self.debug_ui.section = self.debug_ui.section.prev(),
            KeyCode::Tab => self.debug_ui.section = self.debug_ui.section.next(),
            KeyCode::Up | KeyCode::Char('k') => self.debug_move(-1),
            KeyCode::Down | KeyCode::Char('j') => self.debug_move(1),
            KeyCode::Enter | KeyCode::Char(' ') => self.debug_activate(),
            KeyCode::Char('w') => {
                self.prompt = Prompt::Watch {
                    input: String::new(),
                };
            }
            KeyCode::Char('x') if self.debug_ui.section == Section::Watches => {
                let index = self.debug_ui.selected(Section::Watches);
                if let Some(session) = self.debug.as_mut() {
                    session.remove_watch(index);
                }
                self.clamp_debug_ui();
            }
            KeyCode::F(5) if shift => self.stop_debug(),
            KeyCode::F(5) => self.start_or_continue_debug(),
            KeyCode::F(9) => self.toggle_breakpoint(),
            KeyCode::F(10) => self.debug_step(DebugSession::next),
            KeyCode::F(11) if shift => self.debug_step(DebugSession::step_out),
            KeyCode::F(11) => self.debug_step(DebugSession::step_in),
            _ => {}
        }
        true
    }

    // --- Clipboard ---------------------------------------------------------

    fn copy(&mut self) {
        let text = self.editor().doc.selected_text();
        if !text.is_empty() {
            system_clipboard_set(&text);
            self.clipboard = text;
            self.set_message("Copied");
        }
    }

    fn cut(&mut self) {
        let text = self.editor().doc.selected_text();
        if !text.is_empty() {
            system_clipboard_set(&text);
            self.clipboard = text;
            self.editor_mut().doc.delete_selection();
            self.set_message("Cut");
        }
    }

    fn paste(&mut self) {
        let clip = system_clipboard_get()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.clipboard.clone());
        if clip.is_empty() {
            return;
        }
        self.clipboard = clip.clone();
        self.editor_mut().doc.insert_str(&clip);
    }

    /// Inserts externally pasted text (bracketed paste / system clipboard).
    pub fn paste_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(input) = prompt_input_mut(&mut self.prompt) {
            input.push_str(text);
            return;
        }
        self.editor_mut().doc.insert_str(text);
    }

    // --- Editing ergonomics ------------------------------------------------

    /// Inserts a typed character, honouring auto-pairs.
    fn typed_char(&mut self, c: char) {
        let ed = self.editor_mut();
        let doc = &mut ed.doc;
        let opener = matching_open(c);
        let closer = matching_close(c);

        // Quotation characters are their own pair.
        if closer == Some(c) {
            if doc.has_selection() {
                let text = doc.selected_text();
                doc.insert_str(&format!("{c}{text}{c}"));
                return;
            }
            let head = doc.cursor();
            if doc.buffer().char_at(head) == Some(c) {
                doc.move_right(false);
                return;
            }
            doc.insert_str(&format!("{c}{c}"));
            doc.move_left(false);
            return;
        }

        // An opening bracket inserts its matching close.
        if let Some(close) = closer {
            if doc.has_selection() {
                let text = doc.selected_text();
                doc.insert_str(&format!("{c}{text}{close}"));
            } else {
                doc.insert_str(&format!("{c}{close}"));
                doc.move_left(false);
            }
            return;
        }

        // A closing bracket steps over an auto-inserted partner.
        if opener.is_some() {
            let head = doc.cursor();
            if doc.selection().is_empty() && doc.buffer().char_at(head) == Some(c) {
                doc.move_right(false);
                return;
            }
        }

        doc.insert_char(c);
    }

    /// Inserts a newline, copying the current indentation and opening a block.
    fn newline_auto_indent(&mut self) {
        let ed = self.editor_mut();
        let doc = &mut ed.doc;
        let pos = doc.cursor_position();
        let line = doc.buffer().line_str(pos.line);
        let indent: String = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let head = doc.selection().head;
        let before = head.checked_sub(1).and_then(|i| doc.buffer().char_at(i));
        let after = doc.buffer().char_at(head);
        let opens = matches!(before, Some('{') | Some('[') | Some('('));
        let closes = matches!(after, Some('}') | Some(']') | Some(')'));
        doc.insert_newline();
        doc.insert_str(&indent);
        if opens && closes {
            // Put the closer on its own line and step the caret onto the
            // freshly indented inner line.
            doc.insert_str("    ");
            doc.insert_newline();
            doc.insert_str(&indent);
            doc.move_up(false);
            doc.move_line_end(false);
        }
    }

    /// Adds the next occurrence of the word/selection as a caret.
    pub fn select_next_occurrence(&mut self) {
        let case = self.last_search_case;
        if !self.editor_mut().doc.select_next_occurrence(case) {
            self.set_error("No further occurrence");
        }
    }

    /// Toggles a `//`-style comment on the selected or current lines.
    pub fn toggle_comment(&mut self) {
        let marker = self
            .editor()
            .language
            .def()
            .line_comment
            .first()
            .copied()
            .unwrap_or("//");
        let (start_line, end_line) = {
            let doc = &self.editor().doc;
            let (s, e) = doc.selection().range();
            (doc.position_of(s).line, doc.position_of(e).line)
        };
        let all_commented = (start_line..=end_line).all(|line| {
            let text = self.editor().doc.buffer().line_str(line);
            let trimmed = text.trim_start();
            trimmed.is_empty() || trimmed.starts_with(marker)
        });
        let mut edits = Vec::new();
        for line in start_line..=end_line {
            let line_start = self.editor().doc.index_of(Position::new(line, 0));
            let text = self.editor().doc.buffer().line_str(line);
            if text.trim().is_empty() {
                continue;
            }
            if all_commented {
                let stripped = text.strip_prefix(marker).unwrap_or(&text);
                let stripped = stripped.strip_prefix(' ').unwrap_or(stripped);
                let removed = text.chars().count() - stripped.chars().count();
                edits.push((line_start, line_start + removed, String::new()));
            } else {
                let prefix: String = text
                    .chars()
                    .take_while(|c| *c == ' ' || *c == '\t')
                    .collect();
                let at = line_start + prefix.chars().count();
                edits.push((at, at, format!("{marker} ")));
            }
        }
        if edits.is_empty() {
            return;
        }
        self.editor_mut().doc.apply_edits(&edits);
    }

    /// Duplicates the current line (or every selected line).
    pub fn duplicate_line(&mut self) {
        let ed = self.editor_mut();
        let doc = &mut ed.doc;
        let (s, e) = doc.selection().range();
        let start_line = doc.position_of(s).line;
        let end_line = doc.position_of(e).line;
        let line_start = doc.index_of(Position::new(start_line, 0));
        let line_end = doc.index_of(Position::new(end_line, usize::MAX));
        let text = doc.buffer().slice(line_start, line_end);
        let ending = doc.buffer().line_ending().as_str().to_string();
        doc.apply_edits(&[(line_end, line_end, format!("{ending}{text}"))]);
        let caret = line_end + ending.chars().count() + text.chars().count();
        doc.set_cursor(caret.min(doc.buffer().max_char_idx()));
    }

    /// Deletes the current line (or every selected line).
    pub fn delete_line(&mut self) {
        let ed = self.editor_mut();
        let doc = &mut ed.doc;
        let (s, e) = doc.selection().range();
        let start_line = doc.position_of(s).line;
        let end_line = doc.position_of(e).line;
        let start = doc.index_of(Position::new(start_line, 0));
        let last = doc.buffer().len_lines().saturating_sub(1);
        let (from, to) = if end_line < last {
            (start, doc.index_of(Position::new(end_line + 1, 0)))
        } else if start > 0 {
            // Last line: drop the newline that precedes it instead.
            (start - 1, doc.index_of(Position::new(end_line, usize::MAX)))
        } else {
            (start, doc.index_of(Position::new(end_line, usize::MAX)))
        };
        doc.apply_edits(&[(from, to, String::new())]);
        doc.set_cursor(from.min(doc.buffer().max_char_idx()));
    }

    /// Moves the current line (or selection) up or down by one line.
    fn shift_lines(&mut self, delta: i64) {
        let ed = self.editor_mut();
        let doc = &mut ed.doc;
        let pos = doc.cursor_position();
        let line = pos.line as i64;
        let target = line + delta;
        let last = doc.buffer().len_lines().saturating_sub(1) as i64;
        if line < 0 || target < 0 || target > last {
            return;
        }
        let upper = line.min(target) as usize;
        let lower = line.max(target) as usize;
        let upper_start = doc.index_of(Position::new(upper, 0));
        let lower_end = doc.index_of(Position::new(lower, usize::MAX));
        let upper_text = doc
            .buffer()
            .slice(upper_start, doc.index_of(Position::new(upper, usize::MAX)));
        let lower_text = doc
            .buffer()
            .slice(doc.index_of(Position::new(lower, 0)), lower_end);
        let ending = doc.buffer().line_ending().as_str().to_string();
        doc.apply_edits(&[(
            upper_start,
            lower_end,
            format!("{lower_text}{ending}{upper_text}"),
        )]);
        let new_line = (line + delta) as usize;
        let col = pos.col.min(doc.buffer().line_len_chars(new_line));
        doc.set_cursor(doc.index_of(Position::new(new_line, col)));
    }

    pub fn move_line_up(&mut self) {
        self.shift_lines(-1);
    }

    pub fn move_line_down(&mut self) {
        self.shift_lines(1);
    }

    // --- Macros ------------------------------------------------------------

    /// Starts or stops recording a macro (F6).
    fn toggle_macro_recording(&mut self) {
        if self.replaying {
            return;
        }
        if let Some(recorded) = self.recording.take() {
            let count = recorded.len();
            self.last_macro = Some(recorded);
            self.set_message(format!("Recorded macro ({count} keys) — F7 to replay"));
        } else {
            self.recording = Some(Vec::new());
            self.set_message("Recording macro — F6 to stop");
        }
    }

    /// Replays the last recorded macro (F7).
    fn replay_last_macro(&mut self) {
        if self.replaying {
            return;
        }
        let Some(keys) = self.last_macro.clone() else {
            self.set_error("No macro recorded");
            return;
        };
        if keys.is_empty() {
            self.set_message("Macro is empty");
            return;
        }
        self.replaying = true;
        for key in keys {
            self.dispatch_key(key);
        }
        self.replaying = false;
        self.set_message("Replayed macro");
    }

    /// Runs a named macro from the palette.
    fn run_named_macro(&mut self, name: &str) {
        if self.replaying {
            return;
        }
        let Some(keys) = self.macros.get(name).cloned() else {
            self.set_error(format!("No macro named '{name}'"));
            return;
        };
        self.replaying = true;
        for key in keys {
            self.dispatch_key(key);
        }
        self.replaying = false;
        self.set_message(format!("Ran macro '{name}'"));
    }

    /// Stores the last recorded macro under a name.
    fn save_macro(&mut self, name: &str) {
        if name.is_empty() {
            self.set_error("Macro needs a name");
            return;
        }
        let Some(keys) = self.last_macro.clone() else {
            self.set_error("Record a macro first (F6)");
            return;
        };
        self.macros.insert(name.to_string(), keys);
        self.set_message(format!("Saved macro '{name}'"));
    }

    /// Named macros, offered in the command palette.
    fn macro_command_titles(&self) -> Vec<String> {
        let mut names: Vec<&String> = self.macros.keys().collect();
        names.sort();
        names.iter().map(|n| format!("Macro: {n}")).collect()
    }

    // --- Input -------------------------------------------------------------

    /// Handles one key event. Returns true if the app should redraw.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        self.autosave_undo();
        // A replaying macro must not be re-recorded, and cannot nest.
        if self.replaying {
            return self.dispatch_key(key);
        }
        if let Some(recorded) = self.recording.as_mut() {
            // The stop key ends the recording without being part of it.
            if !is_macro_toggle(&key) {
                recorded.push(key);
            }
        }
        self.dispatch_key(key)
    }

    fn dispatch_key(&mut self, key: KeyEvent) -> bool {
        // The self-update dialog is modal and outranks everything else.
        if self.update.is_dialog_open() {
            return self.handle_update_key(key);
        }
        // The language-server consent dialog is modal too: a stray `y` should
        // never end up inserted into the buffer.
        if self.lsp_install.is_dialog_open() {
            return self.handle_lsp_install_key(key);
        }
        if self.diff.is_some() {
            return self.handle_diff_key(key);
        }
        if self.show_help {
            self.show_help = false;
            return true;
        }
        if self.plugin_manager.is_open() {
            return self.handle_plugin_manager_key(key);
        }
        if self.picker.is_open() {
            return self.handle_picker_key(key);
        }
        if self.prompt.is_active() {
            self.handle_prompt_key(key);
            return true;
        }
        if self.debug_ui.focus {
            return self.handle_debug_key(key);
        }
        if self.console_visible {
            self.handle_console_key(key);
            return true;
        }
        self.handle_editor_key(key)
    }

    fn handle_prompt_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let mut moved_selection = false;
        match key.code {
            KeyCode::Esc => {
                self.prompt = Prompt::None;
            }
            KeyCode::Enter => self.commit_prompt(),
            KeyCode::Up => match &mut self.prompt {
                Prompt::Language { selected, .. } | Prompt::FileFinder { selected, .. } => {
                    *selected = selected.saturating_sub(1);
                    moved_selection = true;
                }
                _ => {}
            },
            KeyCode::Down => {
                let current = match &self.prompt {
                    Prompt::Language { input, selected } => Some((input.clone(), *selected, true)),
                    Prompt::FileFinder { input, selected } => {
                        Some((input.clone(), *selected, false))
                    }
                    _ => None,
                };
                if let Some((input, selected, language)) = current {
                    let max = if language {
                        self.language_matches(&input).len()
                    } else {
                        self.file_matches(&input).len()
                    }
                    .saturating_sub(1);
                    match &mut self.prompt {
                        Prompt::Language { selected: s, .. }
                        | Prompt::FileFinder { selected: s, .. } => {
                            *s = (selected + 1).min(max);
                        }
                        _ => {}
                    }
                    moved_selection = true;
                }
            }
            KeyCode::Backspace => {
                if let Some(input) = prompt_input_mut(&mut self.prompt) {
                    input.pop();
                }
            }
            KeyCode::Char(c) if !ctrl => {
                if let Some(input) = prompt_input_mut(&mut self.prompt) {
                    input.push(c);
                }
            }
            _ => {}
        }
        // Editing the query resets the picker highlight to the best match.
        if !moved_selection {
            match &mut self.prompt {
                Prompt::Language { selected, .. } | Prompt::FileFinder { selected, .. } => {
                    *selected = 0;
                }
                _ => {}
            }
        }
    }

    /// Runs the `:` command bar. Unknown commands are evaluated as TextWrite,
    /// so the bar doubles as a REPL (`:selected_text.len()`).
    fn run_command_line(&mut self, input: &str) {
        let input = input.trim();
        if input.is_empty() {
            return;
        }
        let (command, argument) = match input.split_once(char::is_whitespace) {
            Some((command, rest)) => (command, rest.trim()),
            None => (input, ""),
        };
        match command {
            "w" | "write" => self.save(),
            "wq" | "x" => {
                self.save();
                if !self.editor().doc.is_dirty() {
                    self.close_buffer();
                }
            }
            "q" | "quit" => {
                if self.editor().doc.is_dirty() {
                    self.set_error(
                        "Unsaved changes — use :wq to save or :q! to discard".to_string(),
                    );
                } else {
                    self.close_buffer();
                }
            }
            "q!" | "quit!" => self.close_buffer(),
            "e" | "edit" | "open" => {
                if argument.is_empty() {
                    self.prompt = Prompt::OpenFile {
                        input: String::new(),
                    };
                } else {
                    self.open_path(PathBuf::from(argument.trim_matches('"')));
                }
            }
            "theme" => {
                let name = argument.trim_matches('"');
                if name.is_empty() {
                    self.toggle_theme();
                } else if self.apply_theme_name(name) {
                    // `apply_theme_name` already posted the message.
                } else {
                    self.set_error(format!("Unknown theme '{name}'"));
                }
            }
            "set" => self.apply_set_command(argument),
            "help" | "h" => self.show_help = true,
            "noh" | "nohlsearch" => self.message = None,
            "ls" | "files" => {
                let names: Vec<String> = self.editors.iter().map(|ed| ed.title()).collect();
                self.set_message(names.join("  "));
            }
            _ => self.eval_script(input),
        }
    }

    fn apply_set_command(&mut self, argument: &str) {
        match argument {
            "vim" => {
                self.vim = VimState::enabled();
                self.set_message("Vim mode: NORMAL (i to insert, Esc to leave)");
            }
            "novim" => {
                self.vim = VimState::default();
                self.set_message("Vim mode off");
            }
            "diagnostics" | "inline_diagnostics" => {
                self.inline_diagnostics = true;
                self.set_message("Inline diagnostics on");
            }
            "nodiagnostics" | "noinline_diagnostics" => {
                self.inline_diagnostics = false;
                self.set_message("Inline diagnostics off");
            }
            other => self.set_error(format!("Unknown :set option '{other}'")),
        }
    }

    fn commit_prompt(&mut self) {
        let prompt = std::mem::replace(&mut self.prompt, Prompt::None);
        match prompt {
            Prompt::None => {}
            Prompt::OpenFile { input } => {
                let path = PathBuf::from(input.trim());
                self.open_path(path);
            }
            Prompt::SaveAs { input } => self.do_save_as(input),
            Prompt::Find { input } => {
                self.last_search = Some(input.clone());
                self.search(&input, SearchDirection::Forward);
            }
            Prompt::Replace {
                find,
                replace,
                on_replace,
            } => {
                if !on_replace {
                    // First half: capture the find term, then ask for replacement.
                    self.prompt = Prompt::Replace {
                        find,
                        replace,
                        on_replace: true,
                    };
                } else {
                    let n = self.editors[self.active].doc.replace_all(
                        &find,
                        &replace,
                        self.last_search_case,
                    );
                    self.set_message(format!("Replaced {n} occurrence(s)"));
                }
            }
            Prompt::GotoLine { input } => {
                if let Ok(n) = input.trim().parse::<usize>() {
                    let line = n.saturating_sub(1);
                    let ed = &mut self.editors[self.active];
                    let idx = ed.doc.index_of(fast_text_core::Position::new(line, 0));
                    ed.doc.set_cursor(idx);
                }
            }
            Prompt::Language { input, selected } => {
                let matches = self.language_matches(&input);
                let idx = selected.min(matches.len().saturating_sub(1));
                if let Some(name) = matches.get(idx).copied() {
                    self.set_language_by_name(name);
                } else {
                    self.set_error(format!("No language matches '{}'", input.trim()));
                }
            }
            Prompt::Command { input } => {
                let matches = self.command_matches(&input);
                if let Some(title) = matches.first().cloned() {
                    self.run_plugin_command(&title);
                } else if input.trim().is_empty() {
                    self.set_message("No commands registered");
                } else {
                    self.set_error(format!("No command matches '{}'", input.trim()));
                }
            }
            Prompt::Automation { input } => self.run_automation(&input),
            Prompt::Eval { input } => self.eval_script(&input),
            Prompt::WorkspaceSymbols { input } => self.open_workspace_symbols(&input),
            Prompt::CommitMessage { input } => self.commit_changes(&input),
            Prompt::Watch { input } => {
                let expression = input.trim().to_string();
                if !expression.is_empty() {
                    if let Some(session) = self.debug.as_mut() {
                        session.add_watch(expression);
                    }
                    self.debug_ui.open = true;
                }
            }
            Prompt::CommandLine { input } => self.run_command_line(&input),
            Prompt::OpenFolder { input } => self.open_folder(input.trim()),
            Prompt::InstallPlugin { input } => self.install_plugin(input.trim()),
            Prompt::FileFinder { input, selected } => {
                let matches = self.file_matches(&input);
                let idx = selected.min(matches.len().saturating_sub(1));
                match matches.get(idx) {
                    Some(hit) => {
                        let path = hit.path.clone();
                        self.open_path(path);
                    }
                    None => self.set_message("No matching files"),
                }
            }
            Prompt::FindInFiles { input } => self.open_find_in_files(input.trim()),
            Prompt::Rename { input } => self.rename_symbol(input.trim()),
            Prompt::SaveMacro { input } => self.save_macro(input.trim()),
        }
    }

    fn handle_editor_key(&mut self, key: KeyEvent) -> bool {
        self.message = None;
        self.editor_mut().free_scroll = false;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        // The completion popup captures navigation keys while it is open.
        if self.completion.is_some() {
            match key.code {
                KeyCode::Esc => {
                    self.completion = None;
                    return true;
                }
                KeyCode::Up => {
                    self.move_completion(-1);
                    return true;
                }
                KeyCode::Down => {
                    self.move_completion(1);
                    return true;
                }
                KeyCode::Enter | KeyCode::Tab => {
                    self.accept_completion();
                    return true;
                }
                _ => self.completion = None,
            }
        }

        // User keybindings from config.toml win over every built-in binding.
        if let Some(spec) = key_event_to_spec(&key, ctrl, alt, shift) {
            if let Some(name) = self.keybindings.get(&spec).cloned() {
                if !self.run_command(&name) {
                    self.set_error(format!("fast-text: no command named '{name}'"));
                }
                return true;
            }
        }

        // The folder explorer: Ctrl+B focuses it (or hides it when focused).
        if ctrl && matches!(key.code, KeyCode::Char('b')) {
            self.toggle_sidebar();
            return true;
        }
        if ctrl && shift && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S')) {
            let input = self
                .editor()
                .doc
                .path()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            self.prompt = Prompt::SaveAs { input };
            return true;
        }
        if ctrl
            && shift
            && matches!(
                key.code,
                KeyCode::Char('c') | KeyCode::Char('C') | KeyCode::Char('p') | KeyCode::Char('P')
            )
        {
            self.prompt = Prompt::Command {
                input: String::new(),
            };
            return true;
        }
        if ctrl && shift && matches!(key.code, KeyCode::Char('o') | KeyCode::Char('O')) {
            self.prompt = Prompt::OpenFolder {
                input: self.sidebar.root().to_string_lossy().into_owned(),
            };
            return true;
        }
        if ctrl && matches!(key.code, KeyCode::Char('m') | KeyCode::Char('M')) {
            self.open_plugin_manager();
            return true;
        }
        if ctrl && shift && matches!(key.code, KeyCode::Char('f') | KeyCode::Char('F')) {
            self.prompt = Prompt::Find {
                input: self.last_search.clone().unwrap_or_default(),
            };
            return true;
        }
        if ctrl && shift && matches!(key.code, KeyCode::Char('m') | KeyCode::Char('M')) {
            self.show_problems();
            return true;
        }
        if ctrl && shift && matches!(key.code, KeyCode::Char('i') | KeyCode::Char('I')) {
            self.format_document();
            return true;
        }
        if ctrl && shift && matches!(key.code, KeyCode::Char('d') | KeyCode::Char('D')) {
            self.duplicate_line();
            return true;
        }

        // The optional Vim layer intercepts character keys in Normal/Visual
        // mode. Ctrl/Alt shortcuts, function keys and arrows still reach the
        // regular handler, so saving and LSP features keep working.
        if self.vim.mode == VimMode::Insert && key.code == KeyCode::Esc {
            self.vim = VimState {
                mode: VimMode::Normal,
                pending: None,
            };
            self.editor_mut().doc.collapse_selection();
            return true;
        }
        if self.vim.intercepts()
            && !ctrl
            && !alt
            && matches!(
                key.code,
                KeyCode::Char(_) | KeyCode::Esc | KeyCode::Backspace | KeyCode::Enter
            )
        {
            self.handle_vim_key(key);
            return true;
        }

        // Control / function commands first.
        if ctrl {
            match key.code {
                // With more than one pane, Ctrl+arrows move focus between
                // them. With a single pane they keep their editing meaning
                // (Ctrl+Left/Right word motion, Ctrl+Up/Down caret motion).
                KeyCode::Left | KeyCode::Up if self.panes.leaves().len() > 1 => {
                    self.focus_pane(-1);
                    return true;
                }
                KeyCode::Right | KeyCode::Down if self.panes.leaves().len() > 1 => {
                    self.focus_pane(1);
                    return true;
                }
                KeyCode::Char('q') => {
                    self.quit();
                    return true;
                }
                KeyCode::Char('s') => {
                    self.save();
                    return true;
                }
                KeyCode::Char('o') => {
                    self.prompt = Prompt::OpenFile {
                        input: String::new(),
                    };
                    return true;
                }
                KeyCode::Char('n') => {
                    self.new_buffer();
                    return true;
                }
                KeyCode::Char('w') => {
                    self.close_buffer();
                    return true;
                }
                KeyCode::Char('z') => {
                    if shift {
                        self.editor_mut().doc.redo();
                    } else {
                        self.editor_mut().doc.undo();
                    }
                    return true;
                }
                KeyCode::Char('y') => {
                    self.editor_mut().doc.redo();
                    return true;
                }
                KeyCode::Char('a') => {
                    self.editor_mut().doc.select_all();
                    return true;
                }
                KeyCode::Char('p') | KeyCode::Char('P') => {
                    self.prompt = Prompt::Command {
                        input: String::new(),
                    };
                    return true;
                }
                KeyCode::Char('e') => {
                    self.prompt = Prompt::Eval {
                        input: String::new(),
                    };
                    return true;
                }
                KeyCode::Char(' ') => {
                    self.trigger_completion();
                    return true;
                }
                KeyCode::Char('f') if alt => {
                    self.prompt = Prompt::FindInFiles {
                        input: self.last_search.clone().unwrap_or_default(),
                    };
                    return true;
                }
                KeyCode::Char('f') => {
                    self.open_file_finder();
                    return true;
                }
                KeyCode::Char('h') => {
                    self.prompt = Prompt::Replace {
                        find: self.last_search.clone().unwrap_or_default(),
                        replace: String::new(),
                        on_replace: false,
                    };
                    return true;
                }
                KeyCode::Char('g') => {
                    self.prompt = Prompt::GotoLine {
                        input: String::new(),
                    };
                    return true;
                }
                KeyCode::Char('r') => {
                    self.reload_active_from_disk();
                    return true;
                }
                KeyCode::Char('l') => {
                    self.prompt = Prompt::Language {
                        input: String::new(),
                        selected: 0,
                    };
                    return true;
                }
                KeyCode::Char('c') | KeyCode::Char('C') => {
                    if shift {
                        self.prompt = Prompt::Command {
                            input: String::new(),
                        };
                    } else {
                        self.copy();
                    }
                    return true;
                }
                KeyCode::Char('x') => {
                    self.cut();
                    return true;
                }
                KeyCode::Char('v') => {
                    self.paste();
                    return true;
                }
                KeyCode::Char('d') | KeyCode::Char('D') => {
                    self.select_next_occurrence();
                    return true;
                }
                KeyCode::Char('k') | KeyCode::Char('K') => {
                    self.delete_line();
                    return true;
                }
                KeyCode::Char('/') => {
                    self.toggle_comment();
                    return true;
                }
                KeyCode::Char('.') => {
                    self.show_code_actions();
                    return true;
                }
                KeyCode::Char('t') => {
                    self.toggle_theme();
                    return true;
                }
                KeyCode::Left => {
                    self.editor_mut().doc.move_word_backward(shift);
                    return true;
                }
                KeyCode::Right => {
                    self.editor_mut().doc.move_word_forward(shift);
                    return true;
                }
                KeyCode::Home => {
                    self.editor_mut().doc.move_doc_start(shift);
                    return true;
                }
                KeyCode::End => {
                    self.editor_mut().doc.move_doc_end(shift);
                    return true;
                }
                KeyCode::Tab => {
                    self.next_tab();
                    return true;
                }
                KeyCode::BackTab => {
                    self.prev_tab();
                    return true;
                }
                KeyCode::PageDown => {
                    self.next_tab();
                    return true;
                }
                KeyCode::PageUp => {
                    self.prev_tab();
                    return true;
                }
                _ => {}
            }
        }

        // While the explorer holds keyboard focus, its own keys win.
        if self.sidebar.focused() {
            return self.handle_sidebar_key(key);
        }

        // Plugin keybindings (checked before built-in defaults, after the
        // built-in Ctrl commands so plugins can't lock the user out of saving).
        if let Some(spec) = key_event_to_spec(&key, ctrl, alt, shift) {
            let title = self
                .plugins
                .lookup_key(&spec)
                .or_else(|| self.scripts.lookup_key(&spec));
            if let Some(title) = title {
                self.run_plugin_command(&title);
                return true;
            }
        }

        match key.code {
            KeyCode::F(3) if shift => self.find_next(SearchDirection::Backward),
            KeyCode::F(3) => self.find_next(SearchDirection::Forward),
            KeyCode::Char('t') if alt => self.toggle_theme(),
            KeyCode::Char('h') if alt => self.show_help = true,
            KeyCode::Char('r') if alt => {
                self.prompt = Prompt::Automation {
                    input: String::new(),
                }
            }
            // Cursor shapes are built in, so they work with no plugins loaded.
            // An enabled plugin that binds the same key still wins (plugins are
            // consulted just above).
            KeyCode::Char('1') if alt => self.set_cursor_style_builtin(CursorStyle::Bar),
            KeyCode::Char('2') if alt => self.set_cursor_style_builtin(CursorStyle::Block),
            KeyCode::Char('3') if alt => self.set_cursor_style_builtin(CursorStyle::Underline),
            // Alt+M is the terminal-independent fallback for the plugin manager:
            // a legacy terminal reports Ctrl+M as plain Enter, so Alt+M (which
            // arrives as an ESC-prefixed byte) always reaches us.
            KeyCode::Char('m') if alt => self.open_plugin_manager(),
            // Alt+U checks GitHub for a newer release (terminal-independent).
            KeyCode::Char('u') if alt => self.begin_update_check(true),
            KeyCode::Char('c') if alt => self.console_visible = !self.console_visible,
            // Alt+: opens the command bar from any mode. In Vim Normal mode a
            // bare `:` does the same (see `handle_vim_key`).
            KeyCode::Char(':') if alt => {
                self.prompt = Prompt::CommandLine {
                    input: String::new(),
                }
            }
            KeyCode::Char('v') if alt => self.toggle_vim(),
            KeyCode::F(2) => {
                self.prompt = Prompt::SaveAs {
                    input: self
                        .editor()
                        .doc
                        .path()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                }
            }
            KeyCode::F(4) => self.find_next(SearchDirection::Backward),
            KeyCode::F(5) if ctrl => self.run_active_file(),
            KeyCode::F(5) if shift => self.stop_debug(),
            KeyCode::F(5) => self.start_or_continue_debug(),
            KeyCode::F(9) => self.toggle_breakpoint(),
            KeyCode::F(10) => self.debug_step(DebugSession::next),
            KeyCode::F(11) if shift => self.debug_step(DebugSession::step_out),
            KeyCode::F(11) => self.debug_step(DebugSession::step_in),
            KeyCode::F(6) => self.toggle_macro_recording(),
            KeyCode::F(7) => self.replay_last_macro(),
            KeyCode::F(12) if shift => self.show_references(),
            KeyCode::F(12) if ctrl => self.goto_implementation(),
            KeyCode::F(12) => self.goto_definition(),
            KeyCode::Esc => {
                self.editor_mut().doc.collapse_selection();
                self.message = None;
            }
            KeyCode::Char('f') if alt => {
                self.prompt = Prompt::FindInFiles {
                    input: self.last_search.clone().unwrap_or_default(),
                }
            }
            KeyCode::Char('k') if alt => self.show_hover(),
            KeyCode::Char('O') if alt => {
                self.prompt = Prompt::WorkspaceSymbols {
                    input: String::new(),
                }
            }
            KeyCode::Char('o') if alt => self.show_document_symbols(),
            KeyCode::Char('n') if alt => self.open_rename_prompt(),
            KeyCode::Char('z') if alt => self.toggle_fold(),
            KeyCode::Char('Z') if alt => self.fold_all(),
            KeyCode::Char('X') if alt => self.unfold_all(),
            KeyCode::Up if alt && shift => self.editor_mut().doc.add_caret_above(),
            KeyCode::Down if alt && shift => self.editor_mut().doc.add_caret_below(),
            KeyCode::Up if alt => self.move_line_up(),
            KeyCode::Down if alt => self.move_line_down(),
            KeyCode::Left if alt => self.editor_mut().doc.move_word_backward(shift),
            KeyCode::Right if alt => self.editor_mut().doc.move_word_forward(shift),
            KeyCode::Left => self.editor_mut().doc.move_left(shift),
            KeyCode::Right => self.editor_mut().doc.move_right(shift),
            KeyCode::Up => {
                self.editor_mut().doc.move_up(shift);
                self.fold_adjust_vertical(false, shift);
            }
            KeyCode::Down => {
                self.editor_mut().doc.move_down(shift);
                self.fold_adjust_vertical(true, shift);
            }
            KeyCode::Home => self.editor_mut().doc.move_line_start(shift),
            KeyCode::End => self.editor_mut().doc.move_line_end(shift),
            KeyCode::PageUp => {
                let rows = self.viewport_rows.max(1) as usize;
                for _ in 0..rows {
                    self.editor_mut().doc.move_up(shift);
                }
                self.fold_adjust_vertical(false, shift);
            }
            KeyCode::PageDown => {
                let rows = self.viewport_rows.max(1) as usize;
                for _ in 0..rows {
                    self.editor_mut().doc.move_down(shift);
                }
                self.fold_adjust_vertical(true, shift);
            }
            KeyCode::Enter => self.newline_auto_indent(),
            KeyCode::Tab => self.editor_mut().doc.insert_char('\t'),
            KeyCode::Backspace => self.editor_mut().doc.backspace(),
            KeyCode::Delete => self.editor_mut().doc.delete_forward(),
            KeyCode::Char(c) if !ctrl && !alt => self.typed_char(c),
            _ => {}
        }
        true
    }

    /// Enables or disables the Vim layer (`Alt+V`).
    fn toggle_vim(&mut self) {
        if self.vim.mode == VimMode::Disabled {
            self.vim = VimState::enabled();
            self.set_message("Vim mode: NORMAL (i to insert, : for commands)");
        } else {
            self.vim = VimState::default();
            self.set_message("Vim mode off");
        }
    }

    /// Handles one key in Vim Normal/Visual mode.
    fn handle_vim_key(&mut self, key: KeyEvent) {
        let visual = matches!(self.vim.mode, VimMode::Visual | VimMode::VisualLine);
        // A pending operator (`d`, `y`, `g`) combines with the next key.
        if let Some(operator) = self.vim.pending.take() {
            match (operator, key.code) {
                ('d', KeyCode::Char('d')) => self.vim_delete_lines(),
                ('y', KeyCode::Char('y')) => self.vim_yank_lines(),
                ('g', KeyCode::Char('g')) => {
                    self.editor_mut().doc.set_cursor(0);
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.vim = VimState {
                    mode: VimMode::Normal,
                    pending: None,
                };
                self.editor_mut().doc.collapse_selection();
            }
            KeyCode::Backspace => self.editor_mut().doc.move_left(visual),
            KeyCode::Enter => self.editor_mut().doc.move_down(visual),
            KeyCode::Char('h') => self.editor_mut().doc.move_left(visual),
            KeyCode::Char('j') => self.editor_mut().doc.move_down(visual),
            KeyCode::Char('k') => self.editor_mut().doc.move_up(visual),
            KeyCode::Char('l') => self.editor_mut().doc.move_right(visual),
            KeyCode::Char('w') => self.editor_mut().doc.move_word_forward(visual),
            KeyCode::Char('b') => self.editor_mut().doc.move_word_backward(visual),
            KeyCode::Char('e') => self.editor_mut().doc.move_word_forward(visual),
            KeyCode::Char('0') => self.editor_mut().doc.move_line_start(visual),
            KeyCode::Char('$') => self.editor_mut().doc.move_line_end(visual),
            KeyCode::Char('G') => {
                let end = self.editor().doc.buffer().max_char_idx();
                self.editor_mut().doc.set_cursor(end);
            }
            KeyCode::Char('g') => self.vim.pending = Some('g'),
            KeyCode::Char('d') if visual => {
                self.vim_copy_selection();
                self.editor_mut().doc.delete_selection();
                self.vim.mode = VimMode::Normal;
            }
            KeyCode::Char('y') if visual => {
                self.vim_copy_selection();
                self.editor_mut().doc.collapse_selection();
                self.vim.mode = VimMode::Normal;
                self.set_message("Yanked selection");
            }
            KeyCode::Char('c') if visual => {
                self.vim_copy_selection();
                self.editor_mut().doc.delete_selection();
                self.vim.mode = VimMode::Insert;
            }
            KeyCode::Char('x') if visual => {
                self.vim_copy_selection();
                self.editor_mut().doc.delete_selection();
                self.vim.mode = VimMode::Normal;
            }
            KeyCode::Char('x') => self.editor_mut().doc.delete_forward(),
            KeyCode::Char('d') => self.vim.pending = Some('d'),
            KeyCode::Char('y') => self.vim.pending = Some('y'),
            KeyCode::Char('D') => {
                self.editor_mut().doc.move_line_end(false);
                let (start, end) = self.editor().doc.selection_range();
                self.editor_mut().doc.delete_range(start, end);
            }
            KeyCode::Char('C') => {
                self.editor_mut().doc.move_line_end(false);
                let (start, end) = self.editor().doc.selection_range();
                self.editor_mut().doc.delete_range(start, end);
                self.vim.mode = VimMode::Insert;
            }
            KeyCode::Char('s') => {
                self.editor_mut().doc.delete_forward();
                self.vim.mode = VimMode::Insert;
            }
            KeyCode::Char('J') => self.vim_join_lines(),
            KeyCode::Char('v') => {
                if visual {
                    self.editor_mut().doc.collapse_selection();
                    self.vim.mode = VimMode::Normal;
                } else {
                    let at = self.editor().doc.cursor();
                    self.editor_mut().doc.select(at, at);
                    self.vim.mode = VimMode::Visual;
                }
            }
            KeyCode::Char('V') => {
                if self.vim.mode == VimMode::VisualLine {
                    self.editor_mut().doc.collapse_selection();
                    self.vim.mode = VimMode::Normal;
                } else {
                    let (start, end) = self.current_line_range();
                    self.editor_mut().doc.select(start, end);
                    self.vim.mode = VimMode::VisualLine;
                }
            }
            KeyCode::Char('p') => {
                let clip = self.clipboard.clone();
                if !clip.is_empty() {
                    self.editor_mut().doc.insert_str(&clip);
                }
            }
            KeyCode::Char('u') => self.editor_mut().doc.undo(),
            KeyCode::Char(':') => {
                self.prompt = Prompt::CommandLine {
                    input: String::new(),
                };
            }
            KeyCode::Char('i') => self.vim.mode = VimMode::Insert,
            KeyCode::Char('a') => {
                self.editor_mut().doc.move_right(false);
                self.vim.mode = VimMode::Insert;
            }
            KeyCode::Char('A') => {
                self.editor_mut().doc.move_line_end(false);
                self.vim.mode = VimMode::Insert;
            }
            KeyCode::Char('I') => {
                self.editor_mut().doc.move_line_start(false);
                self.vim.mode = VimMode::Insert;
            }
            KeyCode::Char('o') => {
                self.editor_mut().doc.move_line_end(false);
                self.newline_auto_indent();
                self.vim.mode = VimMode::Insert;
            }
            KeyCode::Char('O') => {
                self.editor_mut().doc.move_line_start(false);
                self.newline_auto_indent();
                self.vim.mode = VimMode::Insert;
            }
            _ => {}
        }
    }

    /// Copies the active selection into the yank register and system clipboard.
    fn vim_copy_selection(&mut self) {
        let (start, end) = self.editor().doc.selection_range();
        let text = self.editor().doc.buffer().slice(start, end);
        system_clipboard_set(&text);
        self.clipboard = text;
    }

    /// The character range of the cursor's line, including its newline.
    fn current_line_range(&self) -> (usize, usize) {
        let doc = &self.editor().doc;
        let line = doc.cursor_position().line;
        let start = doc.index_of(Position::new(line, 0));
        let end = if line + 1 < doc.buffer().len_lines() {
            doc.index_of(Position::new(line + 1, 0))
        } else {
            doc.buffer().max_char_idx()
        };
        (start, end)
    }

    fn vim_yank_lines(&mut self) {
        let (start, end) = self.current_line_range();
        let text = self.editor().doc.buffer().slice(start, end);
        system_clipboard_set(&text);
        self.clipboard = text;
        self.set_message("Yanked line");
    }

    fn vim_delete_lines(&mut self) {
        let (start, end) = self.current_line_range();
        self.editor_mut().doc.delete_range(start, end);
    }

    fn vim_join_lines(&mut self) {
        let ed = self.editor_mut();
        let doc = &mut ed.doc;
        let line = doc.cursor_position().line;
        if line + 1 >= doc.buffer().len_lines() {
            return;
        }
        let start = doc.index_of(Position::new(line, doc.buffer().line_len_chars(line)));
        let next = doc.index_of(Position::new(line + 1, 0));
        doc.delete_range(start, next);
        doc.insert_str(" ");
    }

    fn quit(&mut self) {
        self.persist_undo();
        let dirty: Vec<String> = self
            .editors
            .iter()
            .filter(|e| e.doc.is_dirty())
            .map(|e| e.title())
            .collect();
        if dirty.is_empty() {
            self.should_quit = true;
        } else {
            self.set_error(format!(
                "Unsaved changes in {} — press Ctrl+Q again to force quit, or Ctrl+S to save",
                dirty.join(", ")
            ));
            // Second Ctrl+Q within the same message forces quit.
            if self.force_quit_armed {
                self.should_quit = true;
            } else {
                self.force_quit_armed = true;
            }
        }
    }
}

/// Every selectable language name: the hand-curated set plus everything
/// imported from Helix, sorted and de-duplicated.
fn all_language_names() -> Vec<&'static str> {
    fast_text_syntax::all_names()
}

/// `""` for one, `"s"` otherwise.
fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn system_clipboard_get() -> Option<String> {
    let mut cb = arboard::Clipboard::new().ok()?;
    cb.get_text().ok()
}

fn system_clipboard_set(text: &str) {
    if let Ok(mut cb) = arboard::Clipboard::new() {
        let _ = cb.set_text(text.to_string());
    }
}

/// Mutable access to the text input of a prompt, if it has one.
fn prompt_input_mut(prompt: &mut Prompt) -> Option<&mut String> {
    match prompt {
        Prompt::OpenFile { input }
        | Prompt::SaveAs { input }
        | Prompt::Find { input }
        | Prompt::GotoLine { input }
        | Prompt::Language { input, .. }
        | Prompt::Command { input }
        | Prompt::Automation { input }
        | Prompt::Eval { input }
        | Prompt::Watch { input }
        | Prompt::WorkspaceSymbols { input }
        | Prompt::CommitMessage { input }
        | Prompt::CommandLine { input }
        | Prompt::FindInFiles { input }
        | Prompt::Rename { input }
        | Prompt::SaveMacro { input }
        | Prompt::OpenFolder { input }
        | Prompt::InstallPlugin { input }
        | Prompt::FileFinder { input, .. } => Some(input),
        Prompt::Replace {
            find,
            replace,
            on_replace,
        } => {
            if *on_replace {
                Some(replace)
            } else {
                Some(find)
            }
        }
        Prompt::None => None,
    }
}

/// The closing character that pairs with an opening one.
fn matching_close(open: char) -> Option<char> {
    match open {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '"' => Some('"'),
        '\'' => Some('\''),
        '`' => Some('`'),
        _ => None,
    }
}

/// The character column nearest to a display column, expanding tabs. Used by
/// mouse clicks so tabs and wide characters land where they are painted.
fn char_col_at_display(text: &str, display: usize) -> usize {
    let mut col = 0usize;
    for (index, ch) in text.chars().enumerate() {
        if col >= display {
            return index;
        }
        col += if ch == '\t' {
            4 - (col % 4)
        } else {
            UnicodeWidthChar::width(ch).unwrap_or(0).max(1)
        };
    }
    text.chars().count()
}

/// The opening character that a closing one pairs with.
fn matching_open(close: char) -> Option<char> {
    match close {
        ')' => Some('('),
        ']' => Some('['),
        '}' => Some('{'),
        '"' | '\'' | '`' => Some(close),
        _ => None,
    }
}

/// Converts an LSP UTF-16 column into a character column within `line`.
fn utf16_to_char_col(line: &str, utf16: usize) -> usize {
    let mut units = 0;
    let mut col = 0;
    for c in line.chars() {
        if units >= utf16 {
            break;
        }
        units += c.len_utf16();
        col += 1;
    }
    col
}

/// Converts an LSP (line, UTF-16 column) position into a character index.
fn lsp_pos_to_char(doc: &Document, line: u32, character: u32) -> usize {
    let line = line as usize;
    let text = if line < doc.buffer().len_lines() {
        doc.buffer().line_str(line)
    } else {
        String::new()
    };
    let col = utf16_to_char_col(&text, character as usize);
    doc.index_of(Position::new(line, col))
}

/// Converts an LSP range into a pair of character indices.
fn lsp_range_to_chars(doc: &Document, range: &LspRange) -> (usize, usize) {
    (
        lsp_pos_to_char(doc, range.start.line, range.start.character),
        lsp_pos_to_char(doc, range.end.line, range.end.character),
    )
}

/// Whether a key stops macro recording (it is not part of the macro).
fn is_macro_toggle(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::F(6))
}

/// The plugin directories, in load order: the user config first, then the
/// `plugins/` folder next to the working directory.
/// Whether a color reads as dark, from its perceived luminance.
fn is_dark_color(color: Color) -> bool {
    let (r, g, b) = match color {
        Color::Rgb(r, g, b) => (r as f32, g as f32, b as f32),
        Color::Black => (0.0, 0.0, 0.0),
        Color::White | Color::Gray => (255.0, 255.0, 255.0),
        _ => return true,
    };
    (0.299 * r + 0.587 * g + 0.114 * b) < 128.0
}

/// `monokai` → `Monokai`, `solarized-dark` → `Solarized Dark`.
fn theme_display_name(name: &str) -> String {
    name.split('-')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn plugin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = user_plugin_dir() {
        dirs.push(dir);
    }
    dirs.push(PathBuf::from("plugins"));
    dirs
}

/// Where the plugin manager records the plugins that are turned off.
fn plugins_state_path() -> Option<PathBuf> {
    // `~/.config/fast-text/plugins.disabled`, beside the plugin folder.
    user_plugin_dir().map(|dir| dir.with_file_name("plugins.disabled"))
}

/// Whether language-server integration is enabled.
///
/// On by default; set `FAST_TEXT_LSP=0` (or `off`/`false`/`no`) to disable.
fn lsp_enabled() -> bool {
    match std::env::var("FAST_TEXT_LSP") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        ),
        Err(_) => true,
    }
}

/// `FAST_TEXT_UPDATE_CHECK=0` (or off/false/no) forces update checks off,
/// whatever `config.toml` says.
fn env_update_checks_enabled() -> bool {
    match std::env::var("FAST_TEXT_UPDATE_CHECK") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        ),
        Err(_) => true,
    }
}

/// Runs `f` on a background thread. A no-op under `cfg(test)`, so unit tests
/// never reach for the network or spawn installer processes.
fn spawn_worker(f: impl FnOnce() + Send + 'static) {
    #[cfg(not(test))]
    std::thread::spawn(f);
    #[cfg(test)]
    let _ = f;
}

/// Runs a consented installer command and reports a compact error.
///
/// This is only ever called from the background worker started by
/// [`App::begin_lsp_install`]; tests never reach it, so no test spawns a
/// process or touches the network.
fn run_install_command(command: &[String]) -> Result<(), String> {
    let Some((program, args)) = command.split_first() else {
        return Err("the install command is empty".to_string());
    };
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("could not run {program}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("");
    if detail.is_empty() {
        Err(format!("{program} exited with {}", output.status))
    } else {
        Err(format!("{program}: {detail}"))
    }
}

/// Starts a new editor process from the current executable and its arguments.
fn spawn_restarted_editor() -> std::io::Result<()> {
    #[cfg(test)]
    return Ok(());
    #[cfg(not(test))]
    {
        let mut command = fast_text_update::restart_command()?;
        command.spawn()?;
        Ok(())
    }
}

/// `$XDG_CONFIG_HOME/fast-text/plugins`, falling back to `~/.config/fast-text/plugins`.
fn user_plugin_dir() -> Option<PathBuf> {
    crate::registry::plugin_dir()
}

/// Converts a backend key event into a backend-independent [`KeySpec`].
fn key_event_to_spec(key: &KeyEvent, ctrl: bool, alt: bool, shift: bool) -> Option<KeySpec> {
    let name = match key.code {
        KeyCode::Char(' ') => KeyName::Space,
        KeyCode::Char(c) => KeyName::Char(c.to_ascii_lowercase()),
        KeyCode::Enter => KeyName::Enter,
        KeyCode::Esc => KeyName::Esc,
        KeyCode::Tab => KeyName::Tab,
        KeyCode::Backspace => KeyName::Backspace,
        KeyCode::Delete => KeyName::Delete,
        KeyCode::Left => KeyName::Left,
        KeyCode::Right => KeyName::Right,
        KeyCode::Up => KeyName::Up,
        KeyCode::Down => KeyName::Down,
        KeyCode::Home => KeyName::Home,
        KeyCode::End => KeyName::End,
        KeyCode::PageUp => KeyName::PageUp,
        KeyCode::PageDown => KeyName::PageDown,
        KeyCode::F(n) => KeyName::F(n),
        _ => return None,
    };
    Some(KeySpec::new(name, ctrl, alt, shift))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn empty_app() -> App {
        App::new(vec![])
    }

    fn clear_and_type(app: &mut App, text: &str) {
        app.handle_key(ctrl('a'));
        app.handle_key(key(KeyCode::Backspace));
        for c in text.chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
    }

    /// Replaces the active buffer's text with `text`, leaving the caret at 0.
    fn set_text(app: &mut App, text: &str) {
        let doc = &mut app.editor_mut().doc;
        doc.select_all();
        if text.is_empty() {
            doc.delete_selection();
        } else {
            doc.insert_str(text);
        }
        doc.set_cursor(0);
    }

    #[test]
    fn highlighting_steps_in_bounded_chunks() {
        let mut app = empty_app();
        let text = (0..10_000)
            .map(|i| format!("fn f{i}() {{}}"))
            .collect::<Vec<_>>()
            .join("\n");
        set_text(&mut app, &text);

        let ed = app.editor_mut();
        assert!(!ed.highlight_ready(5_000), "far lines start uncomputed");

        let stepped = ed.step_highlight_to(9_000, 500);
        assert_eq!(stepped, 500, "a single step is bounded");
        assert!(!ed.highlight_ready(9_000));

        // A line whose carried state is unknown renders unhighlighted rather
        // than with the wrong state.
        assert!(ed.highlights(9_000).is_empty());

        for _ in 0..40 {
            ed.step_highlight_to(9_000, 500);
        }
        assert!(ed.highlight_ready(9_000), "bounded steps converge");
    }

    #[test]
    fn session_round_trips_tabs_layout_and_cursor() {
        let dir = std::env::temp_dir().join(format!("ft-session-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.rs");
        let b = dir.join("b.rs");
        std::fs::write(&a, "fn main() {}\n").unwrap();
        std::fs::write(&b, "let x = 1;\n").unwrap();

        let mut app =
            App::with_config_and_layout(vec![a.clone(), b.clone()], Config::default(), true);
        app.active = 1;
        app.editor_mut().doc.set_cursor(4);
        app.editor_mut().scroll_line = 0;
        let session = app.snapshot_session();
        assert_eq!(session.editors.len(), 2);
        assert_eq!(session.panes.leaves(), vec![0, 1]);

        let mut restored = App::new(vec![]);
        assert!(restored.restore_session(&session));
        assert_eq!(restored.editors.len(), 2);
        assert_eq!(restored.active, 1);
        assert_eq!(restored.editors[1].doc.cursor(), 4);
        assert_eq!(restored.editors[1].doc.path(), Some(b.as_path()));
        assert_eq!(restored.panes.leaves(), vec![0, 1]);
        assert_eq!(restored.sidebar.root(), canonical(&dir).as_path());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_a_dirty_buffer_asks_first() {
        let mut app = empty_app();
        app.new_buffer();
        clear_and_type(&mut app, "precious");
        assert!(app.editor().doc.is_dirty());
        let count = app.editors.len();

        app.handle_key(ctrl('w'));
        assert_eq!(app.editors.len(), count, "the buffer must stay open");
        assert!(app
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("unsaved changes"));

        app.handle_key(ctrl('w'));
        assert_eq!(app.editors.len(), count - 1, "a second press discards");
    }

    #[test]
    fn editing_disarms_the_close_confirmation() {
        let mut app = empty_app();
        app.new_buffer();
        clear_and_type(&mut app, "first");
        let count = app.editors.len();

        app.handle_key(ctrl('w'));
        assert_eq!(app.editors.len(), count);
        clear_and_type(&mut app, "second");
        app.handle_key(ctrl('w'));
        assert_eq!(app.editors.len(), count, "an edit re-arms the confirmation");
        app.handle_key(ctrl('w'));
        assert_eq!(app.editors.len(), count - 1);
    }

    #[test]
    fn external_changes_reload_a_clean_buffer() {
        let dir = std::env::temp_dir().join(format!("ft-live-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("live.txt");
        std::fs::write(&path, "one\n").unwrap();

        let mut app = App::new(vec![path.clone()]);
        app.check_disk_changes(); // seed the stamp
        std::fs::write(&path, "two\nthree\n").unwrap();
        app.check_disk_changes();

        assert_eq!(app.editor().doc.text(), "two\nthree\n");
        assert!(!app.editor().doc.is_dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_changes_never_clobber_a_dirty_buffer() {
        let dir = std::env::temp_dir().join(format!("ft-live-dirty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dirty.txt");
        std::fs::write(&path, "original\n").unwrap();

        let mut app = App::new(vec![path.clone()]);
        app.check_disk_changes();
        app.editor_mut().doc.insert_str("mine");
        std::fs::write(&path, "theirs\n").unwrap();
        app.check_disk_changes();

        assert!(app.editor().doc.text().contains("mine"));
        assert!(app.external_changes.contains(&path));

        // Ctrl+R takes the version from disk.
        app.reload_active_from_disk();
        assert_eq!(app.editor().doc.text(), "theirs\n");
        assert!(!app.external_changes.contains(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_without_a_file_reports_an_error() {
        let mut app = empty_app();
        app.reload_active_from_disk();
        assert!(app.is_error);
        assert!(app.message.unwrap().contains("no file"));
    }

    #[test]
    fn session_keeps_untitled_scratch_buffers() {
        let mut app = empty_app();
        set_text(&mut app, "scratch text");
        app.editor_mut().doc.set_cursor(3);
        let session = app.snapshot_session();
        assert_eq!(session.editors[0].path, None);
        assert_eq!(
            session.editors[0].untitled_text.as_deref(),
            Some("scratch text")
        );

        let mut restored = App::new(vec![]);
        assert!(restored.restore_session(&session));
        assert_eq!(restored.editor().doc.text(), "scratch text");
        assert_eq!(restored.editor().doc.cursor(), 3);
    }

    #[test]
    fn folding_hides_indented_block() {
        let mut app = empty_app();
        set_text(
            &mut app,
            "fn main() {\n    let x = 1;\n    let y = 2;\n}\nafter\n",
        );
        let ed = app.editor_mut();
        assert!(ed.is_foldable(0));
        assert_eq!(ed.fold_range_at(0), Some((0, 2)));
        ed.toggle_fold();
        assert!(ed.is_fold_start(0));
        assert!(ed.is_hidden(1));
        assert!(ed.is_hidden(2));
        assert!(!ed.is_hidden(3));
        assert_eq!(ed.next_visible_line(1), 3);
        assert_eq!(ed.visible_lines_between(0, 5), 3);
        ed.unfold_all();
        assert!(!ed.is_hidden(1));
    }

    #[test]
    fn reverting_a_hunk_restores_the_baseline() {
        let mut app = empty_app();
        set_text(&mut app, "a\nB\nc\n");
        {
            let ed = app.editor_mut();
            ed.vcs_base = Some("a\nb\nc\n".to_string());
            ed.vcs_base_loaded = true;
            ed.vcs_revision = u64::MAX;
            ed.refresh_vcs_marks();
            assert_eq!(ed.vcs_hunks().len(), 1);
            assert_eq!(ed.vcs_mark(1), Some(crate::vcs::VcsMark::Modified));
        }
        let at = app.editor().doc.index_of(Position::new(1, 0));
        app.editor_mut().doc.set_cursor(at);
        app.revert_hunk();
        assert_eq!(app.editor().doc.text(), "a\nb\nc\n");
    }

    #[test]
    fn fold_aware_vertical_motion_skips_hidden_lines() {
        let mut app = empty_app();
        set_text(&mut app, "a\n    b\n    c\nd\ne\n");
        app.editor_mut().toggle_fold();
        assert!(app.editor().is_hidden(1));

        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.editor().doc.cursor_position().line, 3);
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.editor().doc.cursor_position().line, 0);
    }

    #[test]
    fn fold_all_and_unfold_all() {
        let mut app = empty_app();
        set_text(&mut app, "a\n    b\nc\n    d\ne\n");
        app.fold_all();
        assert!(app.editor().is_hidden(1));
        assert!(app.editor().is_hidden(3));
        assert!(!app.editor().is_hidden(2));
        assert!(!app.editor().is_hidden(4));
        app.unfold_all();
        assert!(!app.editor().is_hidden(1));
        assert!(!app.editor().is_hidden(3));
    }

    #[test]
    fn diff_keys_toggle_scroll_and_close() {
        use crate::diff::{DiffMode, DiffRow, DiffView, LineTag};
        let mut app = empty_app();
        app.diff = Some(DiffView {
            path: PathBuf::from("/tmp/a.rs"),
            title: "a.rs".into(),
            rows: vec![DiffRow {
                tag: LineTag::Context,
                left: Some((1, "a".into())),
                right: Some((1, "a".into())),
            }],
            mode: DiffMode::Unified,
            ratio: 0.5,
            scroll: 0,
            added: 0,
            removed: 0,
            note: None,
        });
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.diff.as_ref().unwrap().mode, DiffMode::SideBySide);
        app.handle_key(key(KeyCode::Char(']')));
        assert!(app.diff.as_ref().unwrap().ratio > 0.5);
        app.handle_key(key(KeyCode::Char('[')));
        app.handle_key(key(KeyCode::Esc));
        assert!(app.diff.is_none());
    }

    #[test]
    fn git_baseline_reads_the_indexed_version() {
        let has_git = std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !has_git {
            return;
        }
        let dir = std::env::temp_dir().join(format!("ft-diff-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        let file = dir.join("a.txt");
        std::fs::write(&file, "old line\n").unwrap();
        assert!(git(&["add", "a.txt"]).status.success());
        let commit = std::process::Command::new("git")
            .args([
                "-c",
                "user.email=t@example.com",
                "-c",
                "user.name=t",
                "commit",
                "-q",
                "-m",
                "x",
            ])
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(commit.status.success());

        std::fs::write(&file, "new line\n").unwrap();
        let (old, note) = git_baseline(&file).unwrap();
        assert_eq!(old, "old line\n");
        assert!(note.is_none());

        let untracked = dir.join("b.txt");
        std::fs::write(&untracked, "fresh\n").unwrap();
        let (old, note) = git_baseline(&untracked).unwrap();
        assert!(old.is_empty());
        assert!(note.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_bridge_reads_and_edits_the_active_buffer() {
        let mut app = empty_app();
        set_text(&mut app, "hello world");

        let state = app.answer_bridge("state", &json!({ "include_text": true }));
        assert_eq!(state["text"], "hello world");
        assert_eq!(state["selection"]["text"], "");
        assert_eq!(state["journal"], Value::Null);

        let edit = app.answer_bridge("edit", &json!({ "start": 0, "end": 5, "text": "goodbye" }));
        assert_eq!(edit["ok"], true);
        assert_eq!(app.editor().doc.text(), "goodbye world");

        // An empty replacement deletes the range.
        app.answer_bridge("edit", &json!({ "start": 0, "end": 8, "text": "" }));
        assert_eq!(app.editor().doc.text(), "world");

        app.answer_bridge("insert", &json!({ "text": "> " }));
        assert_eq!(app.editor().doc.text(), "> world");

        app.answer_bridge("select", &json!({ "start": 0, "end": 2 }));
        assert_eq!(app.editor().doc.selected_text(), "> ");

        app.answer_bridge("goto", &json!({ "line": 0, "col": 2 }));
        assert_eq!(app.editor().doc.cursor(), 2);

        let error = app.answer_bridge("teleport", &Value::Null);
        assert!(error["error"].as_str().unwrap().contains("unsupported"));
    }

    #[test]
    fn the_bridge_lists_buffers_and_refuses_to_save_untitled_ones() {
        let mut app = empty_app();
        let list = app.answer_bridge("buffers", &Value::Null);
        assert_eq!(list["buffers"].as_array().unwrap().len(), 1);
        assert_eq!(list["buffers"][0]["active"], true);

        let saved = app.answer_bridge("save", &Value::Null);
        assert!(saved["error"].as_str().unwrap().contains("no file path"));
    }

    #[test]
    fn opencode_fix_selection_needs_a_selection() {
        let mut app = empty_app();
        app.opencode_fix_selection();
        assert!(app.is_error);
        assert!(app.message.unwrap().contains("Select the code"));
    }

    #[test]
    fn denied_plugin_permissions_are_reported() {
        use fast_text_plugin::{Capabilities, Capability};
        let mut app = empty_app();
        app.plugins.add_plugin_with(
            "locked",
            r#"
                fn poke() { insert("x"); }
                command("Poke", "poke");
            "#,
            Capabilities::none().allow(Capability::Commands),
        );
        app.run_plugin_command("Poke");
        let message = app.message.clone().unwrap_or_default();
        assert!(message.contains("permission denied"), "{message}");
        assert!(message.contains("edit"), "{message}");
    }

    fn add_demo_plugin(app: &mut App) {
        app.plugins.add_plugin(
            "demo",
            r#"
                fn shout() { insert("SHOUT"); }
                command("Shout", "shout");
                bind("ctrl+shift+q", "Shout");
            "#,
        );
    }

    fn add_demo_script(app: &mut App) {
        app.scripts.add_script(
            "demo.tw",
            r#"
                fn tick() {
                    insert("TW")
                }
                command("TextWrite tick", "tick")
                bind("ctrl+shift+t", "TextWrite tick")
            "#,
        );
        assert!(app.scripts.errors.is_empty(), "{:?}", app.scripts.errors);
    }

    #[test]
    fn plugin_command_runs_and_edits() {
        let mut app = empty_app();
        add_demo_plugin(&mut app);
        clear_and_type(&mut app, "hi");
        app.run_plugin_command("Shout");
        assert_eq!(app.editor().doc.text(), "hiSHOUT");
    }

    #[test]
    fn plugin_keybinding_is_dispatched() {
        let mut app = empty_app();
        add_demo_plugin(&mut app);
        clear_and_type(&mut app, "");
        // Ctrl+Shift+Q should trigger the plugin's "Shout".
        let ev = KeyEvent::new(
            KeyCode::Char('Q'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        app.handle_key(ev);
        assert_eq!(app.editor().doc.text(), "SHOUT");
    }

    #[test]
    fn command_palette_filters_and_runs() {
        let mut app = empty_app();
        add_demo_plugin(&mut app);
        clear_and_type(&mut app, "");
        app.handle_key(KeyEvent::new(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert!(matches!(app.prompt, Prompt::Command { .. }));
        for c in "sho".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            app.command_matches("sho").first().map(String::as_str),
            Some("Shout")
        );
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.editor().doc.text(), "SHOUT");
    }

    #[test]
    fn ctrl_f_opens_the_fuzzy_file_finder() {
        let mut app = empty_app();
        app.handle_key(ctrl('f'));
        assert!(matches!(app.prompt, Prompt::FileFinder { .. }));
        assert!(app.file_finder.is_some());
        app.handle_key(key(KeyCode::Esc));
        assert!(matches!(app.prompt, Prompt::None));
    }

    #[test]
    fn ctrl_p_opens_the_command_palette() {
        let mut app = empty_app();
        app.handle_key(ctrl('p'));
        assert!(matches!(app.prompt, Prompt::Command { .. }));
    }

    #[test]
    fn ctrl_shift_f_opens_find() {
        let mut app = empty_app();
        app.handle_key(KeyEvent::new(
            KeyCode::Char('f'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert!(matches!(app.prompt, Prompt::Find { .. }));
    }

    #[test]
    fn locations_open_the_picker_and_jump() {
        use fast_text_lsp::{Location, LspPosition, LspRange};
        let dir = std::env::temp_dir().join(format!("ft-locations-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("demo.rs");
        std::fs::write(&path, "zero\none\ntwo\nthree\nfour\nfive\n").unwrap();

        let mut app = empty_app();
        app.show_locations(
            "References",
            vec![Location {
                uri: fast_text_lsp::path_to_uri(&path),
                range: LspRange {
                    start: LspPosition {
                        line: 4,
                        character: 2,
                    },
                    end: LspPosition {
                        line: 4,
                        character: 6,
                    },
                },
            }],
        );
        assert!(app.picker.is_open());
        app.handle_key(key(KeyCode::Enter));
        // `path_to_uri` canonicalises, and the editor opens the decoded URI.
        let expected = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        assert_eq!(app.editor().doc.path(), Some(expected.as_path()));
        assert_eq!(app.editor().doc.cursor_position().line, 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ide_navigation_without_a_server_reports_an_error() {
        let mut app = empty_app();
        app.show_references();
        assert!(app.is_error);
        assert!(app.message.unwrap().contains("References"));

        let mut app = empty_app();
        app.open_workspace_symbols("main");
        assert!(app.is_error);
        assert!(app.message.unwrap().contains("Workspace symbols"));
    }

    #[test]
    fn problems_without_diagnostics_says_so() {
        let mut app = empty_app();
        app.show_problems();
        assert_eq!(app.message.as_deref(), Some("No problems"));
    }

    #[test]
    fn alt_s_opens_the_workspace_symbol_prompt() {
        let mut app = empty_app();
        app.handle_key(KeyEvent::new(
            KeyCode::Char('O'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        ));
        assert!(matches!(app.prompt, Prompt::WorkspaceSymbols { .. }));
    }

    #[test]
    fn debugging_without_a_file_reports_an_error() {
        let mut app = empty_app();
        app.handle_key(key(KeyCode::F(5)));
        assert!(app.is_error);
        assert!(app
            .message
            .unwrap_or_default()
            .contains("Save the buffer first"));
    }

    #[test]
    fn plugin_set_language_action() {
        let mut app = empty_app();
        app.plugins.add_plugin(
            "lang",
            r#"
                fn make_python() { set_language("python"); }
                command("Make Python", "make_python");
            "#,
        );
        app.run_plugin_command("Make Python");
        assert_eq!(app.editor().language, fast_text_syntax::LanguageId::Python);
    }

    #[test]
    fn textwrite_command_runs_and_edits() {
        let mut app = empty_app();
        add_demo_script(&mut app);
        clear_and_type(&mut app, "hi");
        app.run_plugin_command("TextWrite tick");
        assert_eq!(app.editor().doc.text(), "hiTW");
    }

    #[test]
    fn textwrite_keybinding_is_dispatched() {
        let mut app = empty_app();
        add_demo_script(&mut app);
        clear_and_type(&mut app, "");
        let ev = KeyEvent::new(
            KeyCode::Char('T'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        app.handle_key(ev);
        assert_eq!(app.editor().doc.text(), "TW");
    }

    #[test]
    fn textwrite_command_changes_cursor_style() {
        let mut app = empty_app();
        app.scripts.add_script(
            "cursor.tw",
            r#"
                fn block() { set_cursor_style("block") }
                command("Cursor block", "block")
            "#,
        );
        assert!(app.scripts.errors.is_empty(), "{:?}", app.scripts.errors);
        app.run_plugin_command("Cursor block");
        assert_eq!(app.cursor_style, CursorStyle::Block);
        assert_eq!(app.message.as_deref(), Some("Cursor style: block"));
    }

    #[test]
    fn command_palette_includes_textwrite_commands() {
        let mut app = empty_app();
        add_demo_script(&mut app);
        assert!(app.command_titles().contains(&"TextWrite tick".to_string()));
        assert_eq!(
            app.command_matches("tick").first().map(String::as_str),
            Some("TextWrite tick")
        );
    }

    #[test]
    fn command_palette_exposes_ft_load_failures() {
        let mut app = empty_app();
        app.plugin_load_failures = vec![(
            PathBuf::from("/tmp/plugins/bad-ext"),
            "ft.toml: expected `=`".to_string(),
        )];
        let titles = app.command_titles();
        let title = titles
            .iter()
            .find(|title| title.starts_with("FT error: "))
            .expect("load failure should be in the palette")
            .clone();
        assert!(title.contains("bad-ext"), "{title}");
        assert!(title.contains("expected `=`"), "{title}");
        assert!(title.contains("/tmp/plugins/bad-ext"), "{title}");
        app.run_plugin_command(&title);
        assert!(app.is_error);
        assert_eq!(
            app.message.as_deref(),
            Some("/tmp/plugins/bad-ext: ft.toml: expected `=`")
        );
    }

    #[test]
    fn ctrl_e_evaluates_a_textwrite_expression() {
        let mut app = empty_app();
        clear_and_type(&mut app, "");
        app.handle_key(ctrl('e'));
        assert!(matches!(app.prompt, Prompt::Eval { .. }));
        for c in "1 + 2 * 3".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.prompt, Prompt::None));
        assert_eq!(app.message.as_deref(), Some("7"));
        assert!(!app.is_error);
    }

    #[test]
    fn ctrl_e_applies_editor_actions() {
        let mut app = empty_app();
        clear_and_type(&mut app, "");
        app.handle_key(ctrl('e'));
        for c in "insert(\"abc\")".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.editor().doc.text(), "abc");
    }

    #[test]
    fn ctrl_e_reports_script_errors() {
        let mut app = empty_app();
        app.handle_key(ctrl('e'));
        for c in "1 +".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(app.is_error, "a syntax error should surface as an error");
    }

    #[test]
    fn typing_then_undo_redo() {
        let mut app = empty_app();
        clear_and_type(&mut app, "hello");
        assert_eq!(app.editor().doc.text(), "hello");
        app.handle_key(ctrl('z'));
        assert_eq!(app.editor().doc.text(), "");
        app.handle_key(ctrl('y'));
        assert_eq!(app.editor().doc.text(), "hello");
    }

    #[test]
    fn cut_and_paste_within_editor() {
        let mut app = empty_app();
        clear_and_type(&mut app, "abcdef");
        // Select "bcd" (indices 1..4) then cut.
        app.editor_mut().doc.select(1, 4);
        app.handle_key(ctrl('x'));
        assert_eq!(app.editor().doc.text(), "aef");
        assert_eq!(app.clipboard, "bcd");
        // Paste at end.
        app.editor_mut().doc.set_cursor(3);
        app.handle_key(ctrl('v'));
        assert_eq!(app.editor().doc.text(), "aefbcd");
    }

    #[test]
    fn open_prompt_creates_buffer_for_missing_file() {
        let mut app = empty_app();
        app.handle_key(ctrl('o'));
        assert!(matches!(app.prompt, Prompt::OpenFile { .. }));
        for c in "/tmp/opencode/fast-text-nonexistent-xyz.py".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.prompt, Prompt::None));
        assert!(
            !app.is_error,
            "a missing path should open a new buffer, not error"
        );
        assert_eq!(app.editor().language.name(), "Python");
        assert_eq!(app.editor().title(), "fast-text-nonexistent-xyz.py");
        assert!(!app.editor().is_untitled());
    }

    #[test]
    fn open_prompt_errors_on_unreadable_path() {
        let mut app = empty_app();
        app.handle_key(ctrl('o'));
        // An existing directory exists but cannot be read as text.
        let dir = std::env::temp_dir().to_string_lossy().to_string();
        for c in dir.chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.prompt, Prompt::None));
        assert!(app.is_error);
    }

    #[test]
    fn goto_line_moves_cursor() {
        let mut app = empty_app();
        clear_and_type(&mut app, "one\ntwo\nthree");
        app.handle_key(ctrl('g'));
        for c in "3".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.editor().doc.cursor_position().line, 2);
    }

    #[test]
    fn quit_blocked_when_dirty_then_forced() {
        let mut app = empty_app();
        clear_and_type(&mut app, "x");
        app.handle_key(ctrl('q'));
        assert!(!app.should_quit);
        assert!(app.is_error);
        app.handle_key(ctrl('q'));
        assert!(app.should_quit);
    }

    #[test]
    fn quit_immediately_when_clean() {
        let mut app = empty_app();
        app.handle_key(ctrl('q'));
        assert!(app.should_quit);
    }

    #[test]
    fn language_picker_lists_curated_and_imported() {
        let app = empty_app();
        let all = app.language_matches("");
        assert!(all.contains(&"Rust"), "missing curated Rust");
        assert!(all.contains(&"Plain Text"));
        assert!(all.contains(&"Zig"), "missing imported Zig");
        assert!(all.contains(&"Kotlin"));
        assert!(all.contains(&"Haskell"));
        assert!(all.contains(&"YAML"));
        // Sorted and unique.
        let mut sorted = all.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(all, sorted, "language list should be sorted and unique");
    }

    #[test]
    fn language_picker_filters_by_substring_with_prefix_first() {
        let app = empty_app();
        let hits = app.language_matches("ru");
        assert!(hits.contains(&"Ruby"));
        assert!(hits.contains(&"Rust"));
        // Prefix matches come before substring-only matches.
        let ruby = hits.iter().position(|n| *n == "Ruby").unwrap();
        let perl = hits.iter().position(|n| *n == "Perl");
        if let Some(perl) = perl {
            assert!(ruby < perl, "prefix match should sort first");
        }
    }

    #[test]
    fn ctrl_l_opens_language_picker_and_sets_language() {
        let mut app = empty_app();
        app.handle_key(ctrl('l'));
        assert!(matches!(app.prompt, Prompt::Language { .. }));
        for c in "zig".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        let first = app.language_matches("zig")[0];
        assert_eq!(first, "Zig");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.prompt, Prompt::None));
        assert_eq!(app.editor().language.name(), "Zig");
    }

    #[test]
    fn language_picker_arrow_keys_move_selection() {
        let mut app = empty_app();
        app.handle_key(ctrl('l'));
        for c in "script".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        let count = app.language_matches("script").len();
        assert!(count >= 2, "expected several matches for 'script'");
        // Down then Enter picks the second match, not the first.
        app.handle_key(key(KeyCode::Down));
        let second = app.language_matches("script")[1];
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.editor().language.name(), second);
    }

    #[test]
    fn alt_h_opens_help_and_any_key_closes_it() {
        let mut app = empty_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT));
        assert!(app.show_help, "Alt+H should open help");
        // The help overlay closes on the next key press.
        app.handle_key(key(KeyCode::Char('x')));
        assert!(!app.show_help, "any key should close help");
        // F1 no longer opens help.
        app.handle_key(key(KeyCode::F(1)));
        assert!(!app.show_help, "F1 should no longer open help");
    }

    #[test]
    fn missing_command_line_file_opens_with_detected_language() {
        let dir = std::env::temp_dir().join(format!("ft-cmdline-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("brand_new.py");
        let _ = std::fs::remove_file(&path);

        let app = App::new(vec![path.clone()]);
        assert_eq!(app.editors.len(), 1);
        assert_eq!(
            app.editor().language.name(),
            "Python",
            "a new .py file should be highlighted as Python, not the welcome buffer"
        );
        assert_eq!(app.editor().title(), "brand_new.py");
        assert!(!app.editor().is_untitled());
        assert!(app.editor().doc.text().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_files_still_shows_rust_welcome_buffer() {
        let app = empty_app();
        assert_eq!(app.editor().language.name(), "Rust");
        assert!(app.editor().doc.text().contains("Welcome to Fast Text"));
    }

    #[test]
    fn open_or_new_reports_errors_for_directories() {
        assert!(Editor::open_or_new(std::env::temp_dir()).is_err());
    }

    fn add_automation_script(app: &mut App, source: &str) {
        app.scripts.add_script("auto.tw", source);
        assert!(app.scripts.errors.is_empty(), "{:?}", app.scripts.errors);
    }

    #[test]
    fn immediate_actions_apply_without_waiting() {
        let mut app = empty_app();
        clear_and_type(&mut app, "");
        add_automation_script(
            &mut app,
            r#"
                fn go() {
                    insert("x")
                    set_cursor_style("block")
                }
                command("Go", "go")
            "#,
        );
        app.run_plugin_command("Go");
        assert!(!app.has_pending());
        assert_eq!(app.editor().doc.text(), "x");
        assert_eq!(app.cursor_style, CursorStyle::Block);
    }

    #[test]
    fn waits_schedule_actions_for_later_frames() {
        let mut app = empty_app();
        clear_and_type(&mut app, "");
        add_automation_script(
            &mut app,
            r#"
                fn animate() {
                    insert("a")
                    wait(1000)
                    insert("b")
                }
                command("Animate", "animate")
            "#,
        );
        app.run_plugin_command("Animate");
        // The step before the wait runs at once; the rest is queued.
        assert_eq!(app.editor().doc.text(), "a");
        assert!(app.has_pending());
        // Draining with a future clock applies the remainder.
        app.run_pending_at(Instant::now() + Duration::from_secs(5));
        assert_eq!(app.editor().doc.text(), "ab");
        assert!(!app.has_pending());
    }

    #[test]
    fn alt_r_opens_the_automation_prompt() {
        let mut app = empty_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT));
        assert!(matches!(app.prompt, Prompt::Automation { .. }));
    }

    #[test]
    fn run_automation_compiles_and_plays_a_file() {
        let dir = std::env::temp_dir().join(format!("ft-tui-auto-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("demo.tw");
        std::fs::write(
            &path,
            r#"
                import "fast-text/automator"
                cursor("underline")
                pause(400)
                type_text("hi")
            "#,
        )
        .unwrap();

        let mut app = empty_app();
        clear_and_type(&mut app, "");
        app.run_automation(&path.to_string_lossy());
        assert!(!app.is_error, "unexpected error: {:?}", app.message);
        assert_eq!(app.cursor_style, CursorStyle::Underline);
        assert!(app.has_pending(), "the pause should defer the typing");
        app.run_pending_at(Instant::now() + Duration::from_secs(5));
        assert_eq!(app.editor().doc.text(), "hi");
        assert!(!app.has_pending());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_automation_reports_errors_without_running() {
        let dir = std::env::temp_dir().join(format!("ft-tui-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.tw");
        std::fs::write(&path, "import \"nope/definitely-missing\"\n").unwrap();

        let mut app = empty_app();
        app.run_automation(&path.to_string_lossy());
        assert!(app.is_error, "a missing import should surface as an error");
        assert!(!app.has_pending(), "nothing should run when compile fails");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn textwrite_buffer_hooks_run_on_open_and_save() {
        let dir = std::env::temp_dir().join(format!("ft-tui-hooks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hooked.txt");
        std::fs::write(&path, "hello").unwrap();

        let mut app = empty_app();
        add_automation_script(
            &mut app,
            r#"
                fn on_buffer_open() {
                    insert("<open>")
                }
                fn on_buffer_save() {
                    insert("<save>")
                    save()
                }
            "#,
        );
        assert!(app.scripts.has_hook("on_buffer_open"));
        app.open_path(path.clone());
        assert!(app.editor().doc.text().starts_with("<open>"));
        assert!(!app.in_hook);

        // `save()` inside `on_buffer_save` must not recurse.
        app.save();
        assert!(app.editor().doc.text().contains("<save>"));
        assert!(!app.in_hook);
        assert!(!app.is_error, "unexpected error: {:?}", app.message);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rhai_buffer_hooks_run_alongside_textwrite_ones() {
        let mut app = empty_app();
        clear_and_type(&mut app, "");
        app.plugins.add_plugin(
            "hooks",
            r#"
                fn on_buffer_open() { insert("R"); }
            "#,
        );
        app.scripts.add_script(
            "hooks.tw",
            r#"
                fn on_buffer_open() {
                    insert("T")
                }
            "#,
        );
        assert!(app.scripts.errors.is_empty(), "{:?}", app.scripts.errors);
        app.run_buffer_hooks("on_buffer_open");
        let text = app.editor().doc.text();
        assert!(text.contains('R'), "{text:?}");
        assert!(text.contains('T'), "{text:?}");
    }

    #[test]
    fn automation_prompt_runs_the_named_file() {
        let dir = std::env::temp_dir().join(format!("ft-tui-prompt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("greet.tw");
        std::fs::write(&path, "insert(\"hi\")\n").unwrap();

        let mut app = empty_app();
        clear_and_type(&mut app, "");
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT));
        for c in path.to_string_lossy().chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.prompt, Prompt::None));
        assert!(!app.is_error, "unexpected error: {:?}", app.message);
        assert_eq!(app.editor().doc.text(), "hi");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ctrl_b_toggles_and_focuses_the_sidebar() {
        let mut app = empty_app();
        assert!(!app.sidebar.visible());
        app.handle_key(ctrl('b'));
        assert!(app.sidebar.visible());
        assert!(app.sidebar.focused());
        // Pressing it again while focused hides the explorer.
        app.handle_key(ctrl('b'));
        assert!(!app.sidebar.visible());
        assert!(!app.sidebar.focused());
    }

    #[test]
    fn escape_returns_focus_to_the_editor_without_hiding() {
        let mut app = empty_app();
        app.handle_key(ctrl('b'));
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.sidebar.focused());
        assert!(app.sidebar.visible());
    }

    #[test]
    fn sidebar_enter_opens_the_selected_file() {
        let dir = std::env::temp_dir().join(format!("ft-tui-sidebar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("alpha.txt"), "hello").unwrap();
        std::fs::write(dir.join("beta.txt"), "bye").unwrap();

        let mut app = empty_app();
        app.sidebar.set_root(dir.clone());
        app.sidebar.show();
        // Second entry is beta.txt; open it with Enter.
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.editor().title(), "beta.txt");
        assert_eq!(app.editor().doc.text(), "bye");
        assert!(!app.sidebar.focused(), "focus should return to the editor");

        // While the explorer is unfocused, keys edit the buffer again.
        app.handle_key(key(KeyCode::Char('X')));
        assert_eq!(app.editor().doc.text(), "Xbye");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_folder_command_points_the_explorer() {
        let dir = std::env::temp_dir().join(format!("ft-tui-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut app = empty_app();
        app.open_folder(&dir.to_string_lossy());
        assert!(app.sidebar.visible());
        assert_eq!(app.sidebar.root(), canonical(&dir).as_path());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ctrl_shift_o_opens_the_folder_prompt() {
        let mut app = empty_app();
        let ev = KeyEvent::new(
            KeyCode::Char('O'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        app.handle_key(ev);
        assert!(matches!(app.prompt, Prompt::OpenFolder { .. }));
    }

    #[test]
    fn toggle_sidebar_is_a_builtin_command() {
        let mut app = empty_app();
        assert!(app.command_titles().contains(&"Toggle sidebar".to_string()));
        app.run_plugin_command("Toggle sidebar");
        assert!(app.sidebar.visible());
    }

    #[test]
    fn cursor_styles_are_builtin_commands() {
        let mut app = empty_app();
        app.run_plugin_command("Cursor: block");
        assert_eq!(app.cursor_style, CursorStyle::Block);
        app.run_plugin_command("Cursor: underline");
        assert_eq!(app.cursor_style, CursorStyle::Underline);
        app.run_plugin_command("Cursor: bar");
        assert_eq!(app.cursor_style, CursorStyle::Bar);
    }

    #[test]
    fn manage_plugins_is_a_builtin_command() {
        let mut app = empty_app();
        app.run_plugin_command("Manage plugins");
        assert!(app.plugin_manager.is_open());
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.plugin_manager.is_open());
    }

    #[test]
    fn ctrl_m_opens_the_plugin_manager() {
        let mut app = empty_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL));
        assert!(app.plugin_manager.is_open());
    }

    #[test]
    fn alt_m_opens_the_plugin_manager() {
        // Alt+M works in every terminal, unlike Ctrl+M which collapses to
        // Enter on terminals without the kitty keyboard protocol.
        let mut app = empty_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT));
        assert!(app.plugin_manager.is_open());
    }

    #[test]
    fn plugin_manager_disables_a_plugin() {
        let dir = std::env::temp_dir().join(format!("ft-tui-manager-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("demo.tw"),
            "# Demo plugin.\nfn tick() { insert(\"TW\") }\ncommand_with_desc(\"TextWrite tick\", \"tick\", \"tick\")\n",
        )
        .unwrap();

        let mut app = empty_app();
        app.plugin_manager =
            crate::plugin_manager::PluginManager::discover(vec![dir.clone()], None);
        app.reload_plugins();
        assert!(app.scripts.has_command("TextWrite tick"));

        app.plugin_manager.open();
        assert_eq!(app.plugin_manager.selected, 0);
        app.handle_key(key(KeyCode::Char(' ')));
        assert!(
            !app.scripts.has_command("TextWrite tick"),
            "disabling a plugin removes its commands"
        );
        assert_eq!(app.plugin_manager.enabled_count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_plugin_copies_into_the_plugin_dir() {
        let dir = std::env::temp_dir().join(format!("ft-tui-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.tw");
        std::fs::write(&source, "fn a() {}\ncommand(\"A\", \"a\")\n").unwrap();
        let plugins = dir.join("plugins");

        let mut app = empty_app();
        app.plugin_manager =
            crate::plugin_manager::PluginManager::discover(vec![plugins.clone()], None);
        app.reload_plugins();
        assert!(!app.scripts.has_command("A"));

        app.install_plugin(source.to_str().unwrap());
        assert!(
            plugins.join("source.tw").exists(),
            "plugin copied into place"
        );
        assert!(app.scripts.has_command("A"), "installed plugin is loaded");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_prompt_is_committed() {
        let dir =
            std::env::temp_dir().join(format!("ft-tui-install-prompt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("prompted.tw");
        std::fs::write(&source, "fn b() {}\ncommand(\"B\", \"b\")\n").unwrap();
        let plugins = dir.join("plugins");

        let mut app = empty_app();
        app.plugin_manager =
            crate::plugin_manager::PluginManager::discover(vec![plugins.clone()], None);
        app.reload_plugins();

        app.prompt = Prompt::InstallPlugin {
            input: source.to_string_lossy().into_owned(),
        };
        assert!(app.prompt.is_active());
        // Enter commits the prompt and installs the file.
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.prompt.is_active());
        assert!(plugins.join("prompted.tw").exists());
        assert!(app.scripts.has_command("B"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_plugin_can_be_installed_from_the_manager() {
        let dir = std::env::temp_dir().join(format!("ft-tui-catalog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let mut app = empty_app();
        app.plugin_manager =
            crate::plugin_manager::PluginManager::discover(vec![dir.clone()], None);
        app.reload_plugins();
        assert!(!app.scripts.has_command("Theme: Monokai"));

        // Tab to the catalog, then Enter installs the highlighted plugin.
        app.plugin_manager.open();
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Enter));
        assert!(dir.join("themes.tw").exists(), "installed onto disk");
        assert!(
            app.scripts.has_command("Theme: Monokai"),
            "the installed theme plugin is live"
        );
        assert_eq!(app.plugin_manager.enabled_count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn theme_commands_switch_the_palette() {
        let mut app = empty_app();
        assert_eq!(app.theme_name, "dark");

        assert!(app.run_command("Theme: Monokai"));
        assert_eq!(app.theme_name, "monokai");
        assert!(app.dark_theme);

        assert!(app.run_command("Theme: Light"));
        assert_eq!(app.theme_name, "light");
        assert!(!app.dark_theme);

        // `toggle_theme` flips back to the dark palette.
        app.toggle_theme();
        assert_eq!(app.theme_name, "dark");

        // Config ids work too.
        assert!(app.run_command("theme_nord"));
        assert_eq!(app.theme_name, "nord");
    }

    #[test]
    fn user_theme_overrides_builtin_with_same_name() {
        let mut app = empty_app();
        let mut custom = Theme::dark();
        custom.name = "dark".to_string();
        custom.background = Color::Rgb(1, 2, 3);
        app.user_themes = vec![custom];

        let (resolved, name, dark) = app.resolve_theme("dark").expect("dark resolves");
        assert_eq!(name, "dark");
        assert!(dark);
        assert_eq!(resolved.background, Color::Rgb(1, 2, 3));
        assert!(app.apply_theme_name("dark"));
        assert_eq!(app.theme.background, Color::Rgb(1, 2, 3));
        let titles = app.theme_titles();
        assert_eq!(
            titles
                .iter()
                .filter(|title| title.as_str() == "Theme: dark")
                .count(),
            1,
            "{titles:?}"
        );
    }

    #[test]
    fn plugin_defined_themes_are_usable() {
        let mut app = empty_app();
        let mut scripts = ScriptHost::new();
        scripts.add_script(
            "themes.tw",
            "define_theme(\"Midnight\", { background: 0x0B0E14, keyword: 0xBB9AF7 })\n\
             fn midnight() { set_theme(\"Midnight\") }\n\
             command_with_desc(\"Theme: Midnight\", \"midnight\", \"midnight\")\n",
        );
        assert!(scripts.errors.is_empty(), "{:?}", scripts.errors);
        app.scripts = scripts;
        // Re-apply the config-supplied theme against the new script set.
        app.apply_theme_name("dark");

        assert!(app.run_command("Theme: Midnight"));
        assert_eq!(app.theme_name, "Midnight");
        assert!(app.dark_theme, "the custom background is dark");

        // The action path reaches the same theme.
        app.apply_actions(vec![EditorAction::SetTheme("Midnight".to_string())]);
        assert_eq!(app.theme_name, "Midnight");
    }

    // --- Tabs and mouse ----------------------------------------------------

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn click(column: u16, row: u16) -> MouseEvent {
        mouse(MouseEventKind::Down(MouseButton::Left), column, row)
    }

    /// A fake tab bar: each tab is 8 cells wide with a 1-cell close box.
    fn fake_tabs(app: &mut App) {
        app.tab_hits = (0..app.editors.len())
            .map(|i| {
                let x = (i as u16) * 10;
                TabHit {
                    index: i,
                    label: Rect::new(x, 0, 8, 1),
                    close: Rect::new(x + 8, 0, 1, 1),
                }
            })
            .collect();
    }

    #[test]
    fn ctrl_tab_cycles_between_tabs() {
        let mut app = empty_app();
        app.new_buffer();
        app.new_buffer();
        assert_eq!(app.active, 2);

        let next = KeyEvent::new(KeyCode::Tab, KeyModifiers::CONTROL);
        app.handle_key(next);
        assert_eq!(app.active, 0, "Ctrl+Tab wraps forward");
        let prev = KeyEvent::new(KeyCode::BackTab, KeyModifiers::CONTROL);
        app.handle_key(prev);
        assert_eq!(app.active, 2, "Ctrl+Shift+Tab wraps back");
    }

    #[test]
    fn alt_digits_set_the_cursor_style() {
        let mut app = empty_app();
        assert_eq!(app.cursor_style, CursorStyle::Bar);
        app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::ALT));
        assert_eq!(app.cursor_style, CursorStyle::Block);
        app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT));
        assert_eq!(app.cursor_style, CursorStyle::Underline);
        app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT));
        assert_eq!(app.cursor_style, CursorStyle::Bar);
    }

    #[test]
    fn ctrl_w_closes_the_active_tab() {
        let mut app = empty_app();
        app.new_buffer();
        assert_eq!(app.editors.len(), 2);
        assert_eq!(app.active, 1);
        app.handle_key(ctrl('w'));
        assert_eq!(app.editors.len(), 1);
        assert_eq!(app.active, 0);
    }

    #[test]
    fn clicking_a_tab_switches_to_it() {
        let mut app = empty_app();
        app.new_buffer();
        app.new_buffer();
        app.active = 0;
        fake_tabs(&mut app);

        app.handle_mouse(click(12, 0)); // inside the second tab
        assert_eq!(app.active, 1);
    }

    #[test]
    fn clicking_a_tab_close_box_closes_it() {
        let mut app = empty_app();
        app.new_buffer();
        app.new_buffer();
        assert_eq!(app.editors.len(), 3);
        fake_tabs(&mut app);

        app.handle_mouse(click(18, 0)); // the close box of the second tab
        assert_eq!(app.editors.len(), 2);
    }

    #[test]
    fn clicking_a_file_in_the_explorer_opens_it() {
        let dir = std::env::temp_dir().join(format!("ft-tui-click-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("alpha.txt"), "hello").unwrap();

        let mut app = empty_app();
        app.sidebar.set_root(dir.clone());
        app.sidebar.show();
        app.sidebar
            .set_area(Rect::new(0, 0, 20, 10), Rect::new(1, 1, 18, 8));
        app.sidebar.set_view_height(8);

        app.handle_mouse(click(2, 1));
        assert_eq!(app.editor().title(), "alpha.txt");
        assert_eq!(app.editor().doc.text(), "hello");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scrolling_over_the_explorer_moves_the_selection() {
        let dir = std::env::temp_dir().join(format!("ft-tui-wheel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }

        let mut app = empty_app();
        app.sidebar.set_root(dir.clone());
        app.sidebar.show();
        app.sidebar
            .set_area(Rect::new(0, 0, 20, 10), Rect::new(1, 1, 18, 8));
        app.sidebar.set_view_height(8);
        assert_eq!(app.sidebar.selected(), 0);

        app.handle_mouse(mouse(MouseEventKind::ScrollDown, 2, 1));
        assert!(app.sidebar.selected() > 0);
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, 2, 1));
        assert_eq!(app.sidebar.selected(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn app_with(config: &str) -> App {
        App::with_config(Vec::new(), Config::parse(config))
    }

    #[test]
    fn config_settings_are_applied_at_startup() {
        let app = app_with(
            "[editor]\ncursor_style = \"underline\"\ntheme = \"light\"\nsidebar = true\n[sidebar]\nhidden = true\n",
        );
        assert_eq!(app.cursor_style, CursorStyle::Underline);
        assert!(!app.dark_theme);
        assert!(app.sidebar.visible());
        assert!(app.sidebar.show_hidden());
    }

    #[test]
    fn a_config_warning_is_shown_as_an_error() {
        let app = app_with("[editor]\ncursor_style = \"squiggly\"\n");
        assert!(app.is_error);
        assert!(app.message.unwrap().contains("cursor_style"));
    }

    #[test]
    fn a_user_binding_beats_the_built_in_one() {
        // Ctrl+P normally opens the palette; the config steals it.
        let mut app = app_with("[keys]\n\"ctrl+p\" = \"toggle_sidebar\"\n");
        assert!(!app.sidebar.visible());
        app.handle_key(ctrl('p'));
        assert!(app.sidebar.visible());
        assert!(!app.prompt.is_active(), "the palette must not open");
    }

    #[test]
    fn a_user_binding_can_reach_a_movement_free_command() {
        let mut app = app_with("[keys]\n\"f1\" = \"help\"\n");
        assert!(!app.show_help);
        app.handle_key(key(KeyCode::F(1)));
        assert!(app.show_help);
    }

    #[test]
    fn a_user_binding_may_name_any_command_title() {
        let mut app = app_with("[keys]\n\"alt+g\" = \"Manage plugins\"\n");
        app.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::ALT));
        assert!(app.plugin_manager.is_open());
    }

    #[test]
    fn an_unknown_command_name_reports_an_error() {
        let mut app = app_with("[keys]\n\"alt+z\" = \"does-not-exist\"\n");
        app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::ALT));
        assert!(app.is_error);
        assert!(app.message.unwrap().contains("no command named"));
    }

    #[test]
    fn run_command_accepts_ids_titles_and_plugin_commands() {
        let mut app = empty_app();
        assert!(app.run_command("cursor_block"));
        assert_eq!(app.cursor_style, CursorStyle::Block);
        assert!(app.run_command("Toggle sidebar"));
        assert!(app.sidebar.visible());
        assert!(!app.run_command("no such command"));
    }

    #[test]
    fn the_welcome_screen_mentions_the_config_file() {
        let app = empty_app();
        assert!(app.editor().doc.text().contains("config.toml"));
    }

    // --- Editing ergonomics ------------------------------------------------

    #[test]
    fn pairs_auto_close_and_skip_over() {
        let mut app = empty_app();
        set_text(&mut app, "");
        app.handle_key(key(KeyCode::Char('(')));
        assert_eq!(app.editor().doc.text(), "()");
        assert_eq!(app.editor().doc.cursor(), 1);
        // Typing the closer steps over the auto-inserted one.
        app.handle_key(key(KeyCode::Char(')')));
        assert_eq!(app.editor().doc.text(), "()");
        assert_eq!(app.editor().doc.cursor(), 2);
    }

    #[test]
    fn typing_a_quote_wraps_the_selection() {
        let mut app = empty_app();
        set_text(&mut app, "word");
        app.editor_mut().doc.select_all();
        app.handle_key(key(KeyCode::Char('"')));
        assert_eq!(app.editor().doc.text(), "\"word\"");
    }

    #[test]
    fn newline_between_braces_indents_and_opens_a_block() {
        let mut app = empty_app();
        set_text(&mut app, "");
        app.handle_key(key(KeyCode::Char('{')));
        assert_eq!(app.editor().doc.text(), "{}");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.editor().doc.text(), "{\n    \n}");
        // The caret sits at the end of the freshly indented inner line.
        let pos = app.editor().doc.cursor_position();
        assert_eq!((pos.line, pos.col), (1, 4));
    }

    #[test]
    fn duplicate_line_copies_the_current_line() {
        let mut app = empty_app();
        set_text(&mut app, "one\ntwo");
        // Caret at the end of the second line.
        app.editor_mut().doc.move_doc_end(false);
        app.duplicate_line();
        assert_eq!(app.editor().doc.text(), "one\ntwo\ntwo");
        assert_eq!(app.editor().doc.cursor_position().line, 2);
    }

    #[test]
    fn delete_line_removes_the_current_line() {
        let mut app = empty_app();
        set_text(&mut app, "one\ntwo\nthree");
        app.editor_mut().doc.move_doc_end(false);
        app.delete_line();
        assert_eq!(app.editor().doc.text(), "one\ntwo");
        assert_eq!(app.editor().doc.cursor_position().line, 1);
    }

    #[test]
    fn move_line_down_swaps_with_the_next() {
        let mut app = empty_app();
        set_text(&mut app, "one\ntwo");
        app.editor_mut().doc.move_doc_end(false); // on "two"
        app.move_line_up();
        assert_eq!(app.editor().doc.text(), "two\none");
        assert_eq!(app.editor().doc.cursor_position().line, 0);
    }

    #[test]
    fn toggle_comment_adds_and_removes_a_marker() {
        let mut app = empty_app();
        set_text(&mut app, "let x = 1;");
        app.toggle_comment();
        assert_eq!(app.editor().doc.text(), "// let x = 1;");
        app.toggle_comment();
        assert_eq!(app.editor().doc.text(), "let x = 1;");
    }

    #[test]
    fn toggle_comment_uses_the_language_marker() {
        let mut app = empty_app();
        app.editor_mut().language = fast_text_syntax::LanguageId::Python;
        set_text(&mut app, "x = 1");
        app.toggle_comment();
        assert_eq!(app.editor().doc.text(), "# x = 1");
    }

    #[test]
    fn bracket_match_is_used_when_pairs_are_typed() {
        let mut app = empty_app();
        set_text(&mut app, "");
        app.handle_key(key(KeyCode::Char('[')));
        app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(app.editor().doc.text(), "[]");
        assert_eq!(app.editor().doc.cursor(), 2);
    }

    // --- Macros ------------------------------------------------------------

    #[test]
    fn macro_records_and_replays() {
        let mut app = empty_app();
        set_text(&mut app, "");
        app.handle_key(key(KeyCode::F(6)));
        assert!(app.recording.is_some());
        app.handle_key(key(KeyCode::Char('h')));
        app.handle_key(key(KeyCode::Char('i')));
        app.handle_key(key(KeyCode::F(6)));
        assert!(app.recording.is_none());
        assert_eq!(app.editor().doc.text(), "hi");
        app.handle_key(key(KeyCode::F(7)));
        assert_eq!(app.editor().doc.text(), "hihi");
    }

    #[test]
    fn named_macro_is_saved_and_run_from_the_palette() {
        let mut app = empty_app();
        set_text(&mut app, "");
        app.handle_key(key(KeyCode::F(6)));
        app.handle_key(key(KeyCode::Char('x')));
        app.handle_key(key(KeyCode::F(6)));
        app.save_macro("tick");
        assert!(app.command_titles().contains(&"Macro: tick".to_string()));
        app.run_plugin_command("Macro: tick");
        assert_eq!(app.editor().doc.text(), "xx");
    }

    // --- LSP conversions ---------------------------------------------------

    #[test]
    fn utf16_columns_account_for_surrogate_pairs() {
        // One emoji is two UTF-16 units but a single character.
        assert_eq!(utf16_to_char_col("a😀b", 0), 0);
        assert_eq!(utf16_to_char_col("a😀b", 1), 1);
        assert_eq!(utf16_to_char_col("a😀b", 3), 2);
        assert_eq!(utf16_to_char_col("a😀b", 4), 3);
    }

    #[test]
    fn lsp_ranges_convert_to_character_indices() {
        let mut doc = Document::new();
        doc.insert_str("one\ntw😀o\nthree");
        let range = LspRange {
            start: fast_text_lsp::LspPosition {
                line: 1,
                character: 0,
            },
            end: fast_text_lsp::LspPosition {
                line: 1,
                character: 5,
            },
        };
        let (start, end) = lsp_range_to_chars(&doc, &range);
        assert_eq!(start, 4);
        assert_eq!(end, 8);
        assert_eq!(doc.buffer().slice(start, end), "tw😀o");
    }

    // --- Find in files -----------------------------------------------------

    #[test]
    fn find_in_files_fills_the_picker() {
        let dir = std::env::temp_dir().join(format!("ft-tui-fif-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "alpha\nneedle here\n").unwrap();
        std::fs::write(dir.join("b.txt"), "nothing to see\n").unwrap();

        let mut app = empty_app();
        app.sidebar.set_root(canonical(&dir));
        app.open_find_in_files("needle");
        assert!(app.picker.is_open());
        assert_eq!(app.picker_kind, PickerKind::FindInFiles);
        assert_eq!(app.picker.items().len(), 1);
        // Enter jumps to the hit.
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.picker.is_open());
        assert_eq!(app.editor().title(), "a.txt");
        assert_eq!(app.editor().doc.cursor_position().line, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_in_files_query_typing_filters() {
        let dir = std::env::temp_dir().join(format!("ft-tui-fifq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "alpha\nbeta\n").unwrap();

        let mut app = empty_app();
        app.sidebar.set_root(canonical(&dir));
        app.run_plugin_command("Find in files…");
        assert!(matches!(app.prompt, Prompt::FindInFiles { .. }));
        for c in "alpha".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(app.picker.is_open());
        assert_eq!(app.find_query, "alpha");
        assert_eq!(app.picker.items().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn picker_escape_closes_without_jumping() {
        let mut app = empty_app();
        app.picker.open("Test", vec![PickerItem::new("row")]);
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.picker.is_open());
        assert!(matches!(app.picker_action, PickerAction::None));
    }

    #[test]
    fn picker_rows_activate_on_enter() {
        let mut app = empty_app();
        app.picker_action = PickerAction::Locations(vec![JumpTarget {
            path: PathBuf::from("missing.txt"),
            line: 0,
            col: 0,
        }]);
        app.picker
            .open("Locations", vec![PickerItem::new("missing.txt")]);
        app.handle_key(key(KeyCode::Enter));
        // The picker closes and tries to open the target (which fails).
        assert!(!app.picker.is_open());
    }

    #[test]
    fn commands_are_exposed_in_the_palette() {
        let app = empty_app();
        let titles = app.command_titles();
        for expected in [
            "Find in files…",
            "Document symbols",
            "Rename symbol…",
            "Format document",
            "Code actions",
            "Toggle comment",
            "Duplicate line",
            "Delete line",
            "Move line up",
            "Move line down",
            "Record macro",
            "Stop recording",
            "Replay macro",
            "Save macro…",
            "Check for updates",
        ] {
            assert!(
                titles.contains(&expected.to_string()),
                "missing command: {expected}"
            );
        }
    }

    /// An app whose update record is pointed at a throwaway directory, so
    /// tests never touch the real `~/.config/fast-text`. Every call gets its
    /// own directory: tests run in parallel threads inside one process, so a
    /// shared file would be clobbered by whichever test wrote to it last.
    fn update_test_app() -> (App, PathBuf) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fast-text-tui-update-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let record = dir.join("update-record");
        let mut app = empty_app();
        app.update_checks_enabled = true;
        app.update_record_path = Some(record.clone());
        (app, record)
    }

    #[test]
    fn alt_u_checks_and_offers_a_newer_release() {
        let (mut app, record) = update_test_app();
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::ALT));
        assert_eq!(app.update, UpdateState::Checking);

        // The worker's answer arrives on the next tick.
        app.apply_update_event(UpdateEvent::Checked {
            manual: true,
            result: Ok(Some(Release::from_tag("v9.9.9"))),
        });
        assert_eq!(
            app.update,
            UpdateState::Available {
                tag: "v9.9.9".to_string()
            }
        );

        // "No" closes the dialog and remembers the declined tag.
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.update, UpdateState::Idle);
        let saved = fast_text_update::load_record(&record);
        assert_eq!(saved.declined.as_deref(), Some("v9.9.9"));
    }

    #[test]
    fn accepting_an_update_installs_then_offers_a_restart() {
        let (mut app, _record) = update_test_app();
        let alt_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::ALT);
        app.handle_key(alt_u); // manual check
        app.apply_update_event(UpdateEvent::Checked {
            manual: true,
            result: Ok(Some(Release::from_tag("v9.9.9"))),
        });
        app.handle_key(key(KeyCode::Char('y')));
        assert!(matches!(app.update, UpdateState::Installing { .. }));

        app.apply_update_event(UpdateEvent::Progress {
            message: "Unpacking…".to_string(),
            fraction: Some(0.72),
        });
        match &app.update {
            UpdateState::Installing {
                message, fraction, ..
            } => {
                assert_eq!(message, "Unpacking…");
                assert_eq!(*fraction, Some(0.72));
            }
            other => panic!("unexpected state: {other:?}"),
        }

        app.apply_update_event(UpdateEvent::Installed {
            tag: "v9.9.9".to_string(),
            result: Ok(vec!["fast-text".to_string()]),
        });
        assert_eq!(
            app.update,
            UpdateState::ReadyToRestart {
                tag: "v9.9.9".to_string()
            }
        );

        // Restarting quits this instance (no process is spawned under test).
        app.handle_key(key(KeyCode::Enter));
        assert!(app.should_quit);
    }

    #[test]
    fn a_failed_install_shows_the_error_and_closes_on_a_key() {
        let (mut app, _record) = update_test_app();
        app.apply_update_event(UpdateEvent::Installed {
            tag: "v9.9.9".to_string(),
            result: Err("the download failed".to_string()),
        });
        match &app.update {
            UpdateState::Failed { error, .. } => assert!(error.contains("download failed")),
            other => panic!("unexpected state: {other:?}"),
        }
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.update, UpdateState::Idle);
    }

    #[test]
    fn an_up_to_date_manual_check_reports_so_quietly() {
        let (mut app, _record) = update_test_app();
        app.apply_update_event(UpdateEvent::Checked {
            manual: true,
            result: Ok(None),
        });
        assert_eq!(app.update, UpdateState::Idle);
        assert!(app.message.is_some(), "a manual check should say something");
    }

    #[test]
    fn a_release_equal_to_this_build_is_not_offered() {
        let (mut app, _record) = update_test_app();
        app.apply_update_event(UpdateEvent::Checked {
            manual: true,
            result: Ok(Some(Release::from_tag(env!("CARGO_PKG_VERSION")))),
        });
        assert_eq!(
            app.update,
            UpdateState::Idle,
            "the release already installed must not be offered"
        );
        assert!(
            app.message
                .as_deref()
                .is_some_and(|m| m.contains("up to date")),
            "a manual check should say it is up to date"
        );
    }

    #[test]
    fn a_recent_automatic_check_is_throttled_but_manual_ones_are_not() {
        let (mut app, record) = update_test_app();
        fast_text_update::save_record(
            &record,
            &fast_text_update::CheckRecord {
                last_check: Some(fast_text_update::now_secs()),
                latest: Some("v9.9.9".to_string()),
                declined: Some("v9.9.9".to_string()),
            },
        )
        .unwrap();

        app.begin_update_check(false);
        assert_eq!(
            app.update,
            UpdateState::Idle,
            "a fresh record must throttle"
        );

        app.begin_update_check(true);
        assert_eq!(
            app.update,
            UpdateState::Checking,
            "manual checks always run"
        );

        // A release the user said no to stays quiet on the next day's check.
        fast_text_update::save_record(
            &record,
            &fast_text_update::CheckRecord {
                last_check: Some(fast_text_update::now_secs() - 2 * 24 * 60 * 60),
                latest: Some("v9.9.9".to_string()),
                declined: Some("v9.9.9".to_string()),
            },
        )
        .unwrap();
        app.update = UpdateState::Idle;
        app.begin_update_check(false);
        assert_eq!(
            app.update,
            UpdateState::Idle,
            "a declined release must not be offered again"
        );
    }

    #[test]
    fn update_checks_can_be_switched_off() {
        let (mut app, _record) = update_test_app();
        app.update_checks_enabled = false;
        app.begin_update_check(true);
        assert_eq!(app.update, UpdateState::Idle);
        assert!(
            app.is_error,
            "a manual check with checks off should explain"
        );
    }

    #[test]
    fn the_check_updates_command_is_registered() {
        let (mut app, _record) = update_test_app();
        assert!(app.run_command_id("check_updates"));
        app.update = UpdateState::Idle;
        assert!(app.run_builtin_command("Check for updates"));
    }

    #[test]
    fn ctrl_d_selects_the_next_occurrence() {
        let mut app = empty_app();
        clear_and_type(&mut app, "foo bar foo");
        app.editor_mut().doc.set_cursor(1); // inside the first "foo"
        app.select_next_occurrence(); // selects the word
        assert!(app.editor().doc.has_selection());
        app.select_next_occurrence(); // adds the following occurrence
        assert!(app.editor().doc.has_multi_cursor());
    }

    #[test]
    fn alt_up_moves_the_current_line() {
        let mut app = empty_app();
        set_text(&mut app, "one\ntwo");
        app.editor_mut().doc.move_doc_end(false); // on "two"
        let ev = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
        app.handle_key(ev);
        assert_eq!(app.editor().doc.text(), "two\none");
    }

    #[test]
    fn alt_shift_down_adds_a_secondary_caret() {
        let mut app = empty_app();
        set_text(&mut app, "one\ntwo");
        assert!(!app.editor().doc.has_multi_cursor());
        let ev = KeyEvent::new(KeyCode::Down, KeyModifiers::ALT | KeyModifiers::SHIFT);
        app.handle_key(ev);
        assert!(app.editor().doc.has_multi_cursor());
    }

    #[test]
    fn bundled_plugins_load_without_errors() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let manager = crate::plugin_manager::PluginManager::discover(vec![dir], None);
        assert!(!manager.entries.is_empty(), "expected bundled plugins");
        for entry in &manager.entries {
            assert!(
                entry.error.is_none(),
                "{} failed to load: {:?}",
                entry.name,
                entry.error
            );
        }
    }

    // ------------------------------------------------------------------
    // The console panel (Alt+C)
    // ------------------------------------------------------------------

    fn alt(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)
    }

    #[test]
    fn alt_c_toggles_the_console() {
        let mut app = empty_app();
        assert!(!app.console_visible);
        app.handle_key(alt('c'));
        assert!(app.console_visible);
        app.handle_key(alt('c'));
        assert!(!app.console_visible);
    }

    #[test]
    fn typing_in_the_console_never_reaches_the_buffer() {
        let mut app = empty_app();
        set_text(&mut app, "keep me");
        app.handle_key(alt('c'));
        for c in "echo hi".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(app.console_input, "echo hi");
        assert_eq!(app.editor().doc.text(), "keep me");

        // Backspace edits the console's input, not the document.
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.console_input, "echo h");
        assert_eq!(app.editor().doc.text(), "keep me");

        // Escape closes the panel; the typed text is kept in the buffer.
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.console_visible);
        assert_eq!(app.console_input, "echo h");
    }

    #[test]
    fn console_ctrl_arrows_scroll_fallback_history() {
        let mut app = empty_app();
        app.toggle_console();
        app.console_output = (0..20).map(|i| format!("line {i}")).collect();
        app.handle_console_key(KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL));
        assert_eq!(app.terminal_scroll, 1);
        app.handle_console_key(KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL));
        assert_eq!(app.terminal_scroll, 0);
    }

    #[test]
    fn alt_c_from_inside_the_console_closes_it() {
        let mut app = empty_app();
        app.toggle_console();
        app.handle_key(alt('c'));
        assert!(!app.console_visible);
    }

    #[test]
    fn an_empty_console_command_does_nothing() {
        // Enter with an empty input must return before any command runs, so
        // this test never spawns a process.
        let mut app = empty_app();
        app.toggle_console();
        app.handle_key(key(KeyCode::Enter));
        assert!(app.console_output.is_empty());
        assert!(app.console_visible, "the panel stays open");
    }

    #[test]
    fn the_console_beats_the_editor_for_keys_but_not_for_modals() {
        let mut app = empty_app();
        set_text(&mut app, "doc");

        // The help screen outranks the console: with help open, Alt+C must
        // not reach the panel (dispatch order: help before console).
        app.show_help = true;
        app.handle_key(alt('c'));
        assert!(!app.console_visible, "help has precedence over the console");
        app.show_help = false;

        // With no modal up, Alt+C reaches the console, which then owns keys.
        app.handle_key(alt('c'));
        assert!(app.console_visible);
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.console_input, "x");
        assert_eq!(app.editor().doc.text(), "doc");
    }

    #[test]
    fn console_prompt_dir_shortens_the_home_directory() {
        let home = Path::new("/home/kali");
        assert_eq!(prompt_dir(home, Some(home)), "~");
        assert_eq!(prompt_dir(Path::new("/home/kali/src"), Some(home)), "~/src");
        assert_eq!(prompt_dir(Path::new("/tmp"), Some(home)), "/tmp");
        // A path that only shares a prefix must not look like it is inside home.
        assert_eq!(
            prompt_dir(Path::new("/home/kali2"), Some(home)),
            "/home/kali2"
        );
        assert_eq!(prompt_dir(Path::new("/"), None), "/");
    }

    #[test]
    fn the_console_prompt_names_user_host_and_directory() {
        let mut app = empty_app();
        app.console_cwd = home_dir();
        let header = app.console_prompt_header();
        assert_eq!(app.console_prompt_lead(), "└─$ ");
        assert!(header.starts_with("┌──("), "{header}");
        assert!(header.contains('㉿'), "{header}");
        assert!(header.ends_with(")-[~]"), "{header}");
    }

    #[test]
    fn console_output_parsing_strips_the_cwd_sentinel() {
        let stdout = "hello\nworld\n\n__fast_text_cwd__/tmp/place\n";
        let (lines, cwd) = split_console_output(stdout);
        assert_eq!(lines, vec!["hello", "world"]);
        assert_eq!(cwd.as_deref(), Some(Path::new("/tmp/place")));

        // Output with no sentinel (a command that called `exit`) is untouched.
        let (lines, cwd) = split_console_output("just output\n");
        assert_eq!(lines, vec!["just output"]);
        assert_eq!(cwd, None);
    }

    #[test]
    fn console_history_browses_with_up_and_down() {
        let mut app = empty_app();
        app.toggle_console();
        app.console_history = vec!["ls".to_string(), "pwd".to_string()];
        app.console_input = "draft".to_string();

        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.console_input, "pwd");
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.console_input, "ls");
        // Already at the oldest entry: Up stays put.
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.console_input, "ls");

        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.console_input, "pwd");
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.console_input, "draft", "the draft comes back");
    }

    #[test]
    fn console_shortcuts_edit_the_input() {
        let mut app = empty_app();
        app.toggle_console();
        for c in "make release now".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(ctrl('w'));
        assert_eq!(app.console_input, "make release ");
        app.handle_key(ctrl('u'));
        assert_eq!(app.console_input, "");
        for c in "oops".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        app.handle_key(ctrl('c'));
        assert_eq!(app.console_input, "", "Ctrl+C discards the line");

        app.console_output.push("old".to_string());
        app.handle_key(ctrl('l'));
        assert!(
            app.console_output.is_empty(),
            "Ctrl+L clears the scrollback"
        );
    }

    #[test]
    fn a_missing_language_server_is_offered_once() {
        let mut app = empty_app();
        app.offer_lsp_install(fast_text_syntax::LanguageId::Rust);
        assert!(
            matches!(app.lsp_install, LspInstallState::Offer { .. }),
            "an install recipe exists for Rust"
        );
        // While the dialog is open another offer (for a different language)
        // cannot replace it.
        app.offer_lsp_install(fast_text_syntax::LanguageId::Python);
        assert!(matches!(
            app.lsp_install,
            LspInstallState::Offer { ref hint } if hint.language == fast_text_syntax::LanguageId::Rust
        ));
    }

    #[test]
    fn declining_a_language_server_does_not_spawn_or_nag() {
        let mut app = empty_app();
        app.offer_lsp_install(fast_text_syntax::LanguageId::Python);
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.lsp_install, LspInstallState::Idle);
        assert!(app.lsp_install_rx.is_none(), "declining spawns nothing");
        // The manager remembers the decision, so `tick` stays quiet.
        assert_eq!(
            app.lsp.offer_for(fast_text_syntax::LanguageId::Python),
            None
        );
    }

    #[test]
    fn accepting_a_language_server_starts_the_installer() {
        let mut app = empty_app();
        let before = app.editor().doc.text();
        app.offer_lsp_install(fast_text_syntax::LanguageId::Rust);
        app.handle_key(key(KeyCode::Char('y')));
        assert!(matches!(
            app.lsp_install,
            LspInstallState::Installing { .. }
        ));
        // Stray editing keys belong to the modal while it is installing.
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.editor().doc.text(), before);
    }

    #[test]
    fn an_install_failure_is_reported_and_does_not_reoffer() {
        let mut app = empty_app();
        app.offer_lsp_install(fast_text_syntax::LanguageId::Ruby);
        app.apply_lsp_install_event(LspInstallEvent::Finished {
            language: fast_text_syntax::LanguageId::Ruby,
            result: Err("gem not found".to_string()),
        });
        assert!(matches!(
            app.lsp_install,
            LspInstallState::Failed { ref error, .. } if error == "gem not found"
        ));
        assert!(app.is_error);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.lsp_install, LspInstallState::Idle);
        assert_eq!(
            app.lsp.offer_for(fast_text_syntax::LanguageId::Ruby),
            None,
            "a failed install is not retried automatically"
        );
    }

    #[test]
    fn a_successful_install_clears_the_dialog_and_retries() {
        let mut app = empty_app();
        app.offer_lsp_install(fast_text_syntax::LanguageId::Go);
        app.apply_lsp_install_event(LspInstallEvent::Finished {
            language: fast_text_syntax::LanguageId::Go,
            result: Ok(()),
        });
        assert_eq!(app.lsp_install, LspInstallState::Idle);
        assert_eq!(
            app.lsp.offer_for(fast_text_syntax::LanguageId::Go),
            Some(fast_text_syntax::LanguageId::Go),
            "the next tick probes the newly installed server again"
        );
    }

    #[test]
    fn the_palette_can_offer_and_retry_a_language_server() {
        let mut app = empty_app();
        app.set_language_by_name("Rust");
        assert!(app.run_command("Install language server"));
        assert!(app.lsp_install.is_dialog_open());
        app.handle_key(key(KeyCode::Esc));
        assert!(app.run_command("Retry language server"));
        assert_eq!(app.lsp_install, LspInstallState::Idle);
    }

    // --- Split panes -------------------------------------------------------

    #[test]
    fn a_layout_chain_visits_every_leaf_and_wraps() {
        let layout = PaneLayout::horizontal_chain(0..3);
        assert_eq!(layout.leaves(), vec![0, 1, 2]);
        assert_eq!(layout.next_leaf(2), Some(0));
        assert_eq!(layout.previous_leaf(0), Some(2));
        assert_eq!(layout.first_leaf(), Some(0));
        assert!(layout.contains(1));
        assert!(!layout.contains(9));
    }

    #[test]
    fn removing_a_leaf_collapses_its_split() {
        let mut layout = PaneLayout::horizontal_chain(0..3);
        assert_eq!(
            layout.remove(1),
            Some(0),
            "focus falls back to the left pane"
        );
        assert_eq!(layout.leaves(), vec![0, 2]);
        layout.shift_after(0);
        assert_eq!(layout.leaves(), vec![0, 1]);
        assert_eq!(layout.remove(0), Some(1));
        assert_eq!(layout.leaves(), vec![1]);
    }

    #[test]
    fn split_and_focus_keys_work_on_a_multi_pane_app() {
        let mut app = empty_app();
        app.split_active(SplitDirection::Horizontal);
        assert_eq!(app.editors.len(), 2);
        assert_eq!(app.panes.leaves(), vec![0, 1]);
        assert_eq!(app.active, 1, "the new pane gets focus");
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(app.active, 0);
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
        assert_eq!(app.active, 1);
        // Closing a pane collapses the split and leaves one buffer.
        app.handle_key(ctrl('w'));
        assert_eq!(app.editors.len(), 1);
        assert_eq!(app.panes.leaves(), vec![0]);
    }

    #[test]
    fn ctrl_arrows_still_edit_text_with_one_pane() {
        let mut app = empty_app();
        set_text(&mut app, "one two");
        app.editor_mut().doc.set_cursor(7);
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        let pos = app.editor().doc.cursor_position();
        assert_eq!(pos.col, 4, "Ctrl+Left moves by word in a single pane");
    }

    #[test]
    fn with_layout_builds_a_pane_per_file() {
        let app = App::with_config_and_layout(
            vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")],
            Config::default(),
            true,
        );
        assert_eq!(app.panes.leaves(), vec![0, 1]);
        assert_eq!(app.active, 0);
        let tabs = App::with_config(
            vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")],
            Config::default(),
        );
        assert_eq!(tabs.panes.leaves(), vec![0], "without -O files are tabs");
    }
}

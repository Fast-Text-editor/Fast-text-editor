//! Version-control abstraction for Fast Text.
//!
//! [`VcsProvider`] hides the difference between Git and Jujutsu (jj): file
//! status, the committed ("base") content of a file, a short head label and
//! the commit log. The built-in providers shell out to the installed CLI so
//! the editor inherits the user's credentials and repository configuration
//! without linking a heavy VCS library; a frontend can supply its own
//! provider instead.
//!
//! [`detect`] prefers Jujutsu when a `.jj` directory is present (colocated
//! repositories have both `.jj` and `.git`) and falls back to Git.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The state of one file relative to the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    /// A merge conflict (Git `U*`, jj conflicted file).
    Conflict,
    Untracked,
}

impl FileStatus {
    /// One-letter badge shown by the explorer.
    pub fn badge(self) -> &'static str {
        match self {
            FileStatus::Added => "A",
            FileStatus::Modified => "M",
            FileStatus::Deleted => "D",
            FileStatus::Renamed => "R",
            FileStatus::Conflict => "C",
            FileStatus::Untracked => "?",
        }
    }

    /// Human name for the details pane.
    pub fn label(self) -> &'static str {
        match self {
            FileStatus::Added => "added",
            FileStatus::Modified => "modified",
            FileStatus::Deleted => "deleted",
            FileStatus::Renamed => "renamed",
            FileStatus::Conflict => "conflict",
            FileStatus::Untracked => "untracked",
        }
    }
}

/// One commit in the log.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommitSummary {
    /// Short id (`a1b2c3d` for Git, the change id for jj).
    pub id: String,
    /// First line of the message.
    pub summary: String,
    pub author: String,
    /// Relative date, when the backend provides one.
    pub when: String,
}

/// What the editor needs from a version-control backend.
pub trait VcsProvider: Send + Sync {
    /// `"git"` or `"jj"`.
    fn name(&self) -> &'static str;

    /// Repository root.
    fn root(&self) -> &Path;

    /// Short branch, bookmark or change label for the status bar.
    fn head_label(&self) -> Result<String, String>;

    /// Every changed file in the working copy.
    fn status(&self) -> Result<Vec<(PathBuf, FileStatus)>, String>;

    /// The committed content of `path` (HEAD for Git, `@-` for jj), used as
    /// the baseline for in-memory gutter diffs.
    fn file_base_content(&self, path: &Path) -> Result<String, String>;

    /// Recent commits, newest first.
    fn log(&self, limit: usize) -> Result<Vec<CommitSummary>, String>;

    /// Commits the working copy with `message`, when the backend supports it.
    fn commit(&self, _message: &str) -> Result<String, String> {
        Err(format!("{} cannot commit from Fast Text", self.name()))
    }

    /// `path` relative to the repository root, with `/` separators.
    fn relative(&self, path: &Path) -> Result<String, String> {
        let root = std::fs::canonicalize(self.root()).unwrap_or_else(|_| self.root().to_path_buf());
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        path.strip_prefix(&root)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .map_err(|_| format!("{} is outside the repository", path.display()))
    }
}

/// Finds the version-control backend for `start`, walking up to the filesystem
/// root. Jujutsu wins over Git in a colocated repository.
pub fn detect(start: &Path) -> Option<Box<dyn VcsProvider>> {
    let start = std::fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    for dir in start.ancestors() {
        if dir.join(".jj").is_dir() {
            return Some(Box::new(JjProvider::new(dir.to_path_buf())));
        }
        if dir.join(".git").exists() {
            return Some(Box::new(GitProvider::new(dir.to_path_buf())));
        }
    }
    None
}

/// Runs `program args…` in `cwd`, returning trimmed stdout.
fn run(program: &str, args: &[&str], cwd: &Path) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("{program} exited with {}", out.status)
        } else {
            stderr
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

// ---------------------------------------------------------------------------
// Git
// ---------------------------------------------------------------------------

/// Git via the `git` CLI.
#[derive(Debug, Clone)]
pub struct GitProvider {
    root: PathBuf,
}

impl GitProvider {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn git(&self, args: &[&str]) -> Result<String, String> {
        run("git", args, &self.root)
    }
}

impl VcsProvider for GitProvider {
    fn name(&self) -> &'static str {
        "git"
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn head_label(&self) -> Result<String, String> {
        let branch = self.git(&["rev-parse", "--abbrev-ref", "HEAD"])?;
        let branch = branch.trim();
        if branch.is_empty() || branch == "HEAD" {
            let sha = self.git(&["rev-parse", "--short", "HEAD"])?;
            return Ok(format!("@{}", sha.trim()));
        }
        Ok(branch.to_string())
    }

    fn status(&self) -> Result<Vec<(PathBuf, FileStatus)>, String> {
        let out = self.git(&["status", "--porcelain=v1", "-z"])?;
        Ok(parse_git_status(out.as_bytes()))
    }

    fn file_base_content(&self, path: &Path) -> Result<String, String> {
        let rel = self.relative(path)?;
        self.git(&["show", &format!("HEAD:{rel}")])
    }

    fn log(&self, limit: usize) -> Result<Vec<CommitSummary>, String> {
        let n = format!("-n{limit}");
        let format = "--pretty=format:%h%x1f%s%x1f%an%x1f%ar%x1e";
        let out = self.git(&["log", &n, format])?;
        Ok(parse_log(&out))
    }

    fn commit(&self, message: &str) -> Result<String, String> {
        self.git(&["commit", "-am", message])
    }
}

/// Parses `git status --porcelain=v1 -z`.
fn parse_git_status(output: &[u8]) -> Vec<(PathBuf, FileStatus)> {
    let mut out = Vec::new();
    let mut fields = output.split(|b| *b == 0).filter(|f| !f.is_empty());
    while let Some(field) = fields.next() {
        if field.len() < 4 {
            continue;
        }
        let x = field[0] as char;
        let y = field[1] as char;
        let path = String::from_utf8_lossy(&field[3..]).into_owned();
        // Renames and copies carry the original path as the next field.
        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            let _ = fields.next();
        }
        let status = match (x, y) {
            ('?', '?') => FileStatus::Untracked,
            ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D') => FileStatus::Conflict,
            ('D', _) | (_, 'D') => FileStatus::Deleted,
            ('A', _) => FileStatus::Added,
            ('R', _) => FileStatus::Renamed,
            _ => FileStatus::Modified,
        };
        out.push((PathBuf::from(path), status));
    }
    out
}

/// Parses records separated by `\x1e` and fields by `\x1f`.
fn parse_log(output: &str) -> Vec<CommitSummary> {
    output
        .split('\u{1e}')
        .filter_map(|record| {
            let record = record.trim_start_matches(['\n', '\r']);
            if record.is_empty() {
                return None;
            }
            let mut fields = record.split('\u{1f}');
            let id = fields.next().unwrap_or("").trim().to_string();
            if id.is_empty() {
                return None;
            }
            Some(CommitSummary {
                id,
                summary: fields.next().unwrap_or("").to_string(),
                author: fields.next().unwrap_or("").to_string(),
                when: fields.next().unwrap_or("").to_string(),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Jujutsu
// ---------------------------------------------------------------------------

/// Jujutsu via the `jj` CLI.
#[derive(Debug, Clone)]
pub struct JjProvider {
    root: PathBuf,
}

impl JjProvider {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn jj(&self, args: &[&str]) -> Result<String, String> {
        run("jj", args, &self.root)
    }
}

impl VcsProvider for JjProvider {
    fn name(&self) -> &'static str {
        "jj"
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn head_label(&self) -> Result<String, String> {
        let id = self.jj(&["log", "-r", "@", "--no-graph", "-T", "commit_id.short()"])?;
        Ok(format!("@{}", id.trim()))
    }

    fn status(&self) -> Result<Vec<(PathBuf, FileStatus)>, String> {
        let out = self.jj(&["diff", "--summary", "-r", "@"])?;
        Ok(parse_jj_summary(&out))
    }

    fn file_base_content(&self, path: &Path) -> Result<String, String> {
        let rel = self.relative(path)?;
        self.jj(&["file", "show", "-r", "@-", &rel])
    }

    fn log(&self, limit: usize) -> Result<Vec<CommitSummary>, String> {
        let template = "commit_id.short() ++ \"\\t\" ++ description.first_line() ++ \"\\n\"";
        let out = self.jj(&["log", "--no-graph", "-r", "::@", "-T", template])?;
        Ok(out
            .lines()
            .filter_map(|line| {
                let (id, summary) = line.split_once('\t')?;
                Some(CommitSummary {
                    id: id.trim().to_string(),
                    summary: summary.to_string(),
                    ..Default::default()
                })
            })
            .take(limit)
            .collect())
    }

    fn commit(&self, message: &str) -> Result<String, String> {
        self.jj(&["describe", "-m", message])?;
        self.jj(&["new"])?;
        Ok("jj: described the change and started a new one".to_string())
    }
}

/// Expands Jujutsu's compact rename paths, e.g. `src/{old.rs => new.rs}`
/// or plain `old.rs => new.rs`, to the new path (`src/new.rs`).
fn jj_rename_target(rest: &str) -> String {
    if let Some(open) = rest.find('{') {
        let (prefix, braced) = rest.split_at(open);
        let inner = &braced[1..];
        if let Some((inside, suffix)) = inner.split_once('}') {
            if let Some((_, new)) = inside.split_once("=> ") {
                return format!("{prefix}{}{suffix}", new.trim());
            }
        }
    }
    match rest.split_once("=> ") {
        Some((_, new)) => new.trim().to_string(),
        None => rest.to_string(),
    }
}

/// Parses `jj diff --summary` (`M path`, `A path`, `R {old => new}`).
fn parse_jj_summary(output: &str) -> Vec<(PathBuf, FileStatus)> {
    let mut out = Vec::new();
    for line in output.lines() {
        let line = line.trim_end();
        if line.len() < 2 {
            continue;
        }
        let code = line.chars().next().unwrap_or(' ');
        let rest = line[1..].trim();
        if rest.is_empty() {
            continue;
        }
        let path = if code == 'R' {
            jj_rename_target(rest)
        } else {
            rest.to_string()
        };
        let status = match code {
            'A' => FileStatus::Added,
            'D' => FileStatus::Deleted,
            'R' => FileStatus::Renamed,
            'C' => FileStatus::Conflict,
            _ => FileStatus::Modified,
        };
        out.push((PathBuf::from(path), status));
    }
    out
}

/// One contiguous changed block, in 0-based line numbers.
///
/// `start..end` is the range on the current buffer (empty for a pure
/// deletion, where `start == end`) and `base_start..base_end` the matching
/// range in the committed baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HunkRange {
    pub start: usize,
    pub end: usize,
    pub base_start: usize,
    pub base_end: usize,
}

impl HunkRange {
    /// Whether a 0-based line falls inside the hunk (insertion points count).
    pub fn contains(&self, line: usize) -> bool {
        if self.start == self.end {
            line == self.start
        } else {
            line >= self.start && line < self.end
        }
    }
}

/// Groups a line diff into hunks for navigation and reverting.
///
/// Changed rows that are only separated by context lines become separate
/// hunks, matching what "next hunk" means in an editor.
pub fn hunks(base: &str, current: &str) -> Vec<HunkRange> {
    let mut out = Vec::new();
    let mut active: Option<HunkRange> = None;
    let mut next_left = 0usize; // 0-based baseline line at the cursor
    let mut next_right = 0usize; // 0-based current line at the cursor

    for row in linediff::rows(base, current) {
        match row.tag {
            linediff::Tag::Context => {
                if let Some(hunk) = active.take() {
                    out.push(hunk);
                }
                if let Some(n) = row.left {
                    next_left = n;
                }
                if let Some(n) = row.right {
                    next_right = n;
                }
            }
            _ => {
                let hunk = active.get_or_insert(HunkRange {
                    start: next_right,
                    end: next_right,
                    base_start: next_left,
                    base_end: next_left,
                });
                if let Some(n) = row.left {
                    let index = n.saturating_sub(1);
                    hunk.base_start = hunk.base_start.min(index);
                    hunk.base_end = hunk.base_end.max(n);
                    next_left = n;
                }
                if let Some(n) = row.right {
                    let index = n.saturating_sub(1);
                    hunk.start = hunk.start.min(index);
                    hunk.end = hunk.end.max(n);
                    next_right = n;
                }
            }
        }
    }
    if let Some(hunk) = active.take() {
        out.push(hunk);
    }
    out
}

/// A gutter mark for one line relative to the committed baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineMark {
    Added,
    Modified,
    Deleted,
}

impl LineMark {
    /// The one-character gutter glyph.
    pub fn as_char(self) -> char {
        match self {
            LineMark::Added => '+',
            LineMark::Modified => '~',
            LineMark::Deleted => '▾',
        }
    }
}

/// Maps a line diff onto gutter marks: added/modified lines on the new side,
/// a deletion marker on the line where removed text used to be.
pub fn marks_from_diff(base: &str, current: &str) -> std::collections::HashMap<usize, LineMark> {
    use std::collections::HashMap;

    let mut marks = HashMap::new();
    let mut pending_delete = false;
    let mut last_right = 0usize;
    for row in linediff::rows(base, current) {
        match row.tag {
            linediff::Tag::Context => {}
            linediff::Tag::Added => {
                if let Some(n) = row.right {
                    marks.insert(n - 1, LineMark::Added);
                    last_right = n;
                }
                pending_delete = false;
            }
            linediff::Tag::Modified => {
                if let Some(n) = row.right {
                    marks.insert(n - 1, LineMark::Modified);
                    last_right = n;
                }
                pending_delete = false;
            }
            linediff::Tag::Removed => pending_delete = true,
        }
        if pending_delete {
            if let Some(n) = row.right {
                marks.entry(n - 1).or_insert(LineMark::Deleted);
                last_right = n;
                pending_delete = false;
            }
        }
    }
    if pending_delete {
        marks.insert(last_right.saturating_sub(1), LineMark::Deleted);
    }
    marks
}

/// A minimal line diff (Myers, with head/tail trimming) shared by the hunk and
/// gutter-mark helpers. Rows carry 1-based line numbers for each side.
mod linediff {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Tag {
        Context,
        Added,
        Removed,
        Modified,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Row {
        pub tag: Tag,
        pub left: Option<usize>,
        pub right: Option<usize>,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Op {
        Keep,
        Del,
        Ins,
    }

    pub fn rows(old: &str, new: &str) -> Vec<Row> {
        let a: Vec<&str> = old.lines().collect();
        let b: Vec<&str> = new.lines().collect();

        let mut prefix = 0;
        while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < a.len() - prefix
            && suffix < b.len() - prefix
            && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let a_mid = &a[prefix..a.len() - suffix];
        let b_mid = &b[prefix..b.len() - suffix];
        let ops = compute_ops(a_mid, b_mid).unwrap_or_else(|| {
            let mut ops = Vec::with_capacity(a_mid.len() + b_mid.len());
            ops.extend(std::iter::repeat(Op::Del).take(a_mid.len()));
            ops.extend(std::iter::repeat(Op::Ins).take(b_mid.len()));
            ops
        });

        let mut out = Vec::new();
        let mut left = 1usize;
        let mut right = 1usize;
        for _ in 0..prefix {
            out.push(Row {
                tag: Tag::Context,
                left: Some(left),
                right: Some(right),
            });
            left += 1;
            right += 1;
        }

        let mut deletes: Vec<usize> = Vec::new();
        let mut inserts: Vec<usize> = Vec::new();
        for op in ops {
            match op {
                Op::Keep => {
                    flush(&mut deletes, &mut inserts, &mut out);
                    out.push(Row {
                        tag: Tag::Context,
                        left: Some(left),
                        right: Some(right),
                    });
                    left += 1;
                    right += 1;
                }
                Op::Del => {
                    deletes.push(left);
                    left += 1;
                }
                Op::Ins => {
                    inserts.push(right);
                    right += 1;
                }
            }
        }
        flush(&mut deletes, &mut inserts, &mut out);

        for _ in 0..suffix {
            out.push(Row {
                tag: Tag::Context,
                left: Some(left),
                right: Some(right),
            });
            left += 1;
            right += 1;
        }
        out
    }

    fn flush(deletes: &mut Vec<usize>, inserts: &mut Vec<usize>, out: &mut Vec<Row>) {
        let count = deletes.len().max(inserts.len());
        for i in 0..count {
            let left = deletes.get(i).copied();
            let right = inserts.get(i).copied();
            let tag = match (left, right) {
                (Some(_), Some(_)) => Tag::Modified,
                (Some(_), None) => Tag::Removed,
                (None, Some(_)) => Tag::Added,
                (None, None) => continue,
            };
            out.push(Row { tag, left, right });
        }
        deletes.clear();
        inserts.clear();
    }

    /// Myers' shortest edit script, bounded so a huge, mostly-different file
    /// falls back to a block replace instead of blowing up.
    fn compute_ops(a: &[&str], b: &[&str]) -> Option<Vec<Op>> {
        const MAX_EDITS: isize = 2000;

        let n = a.len() as isize;
        let m = b.len() as isize;
        if n == 0 && m == 0 {
            return Some(Vec::new());
        }
        let max = n + m;
        let offset = max + 1;
        let size = (2 * max + 3) as usize;
        let mut v = vec![0isize; size];
        let mut trace: Vec<Vec<isize>> = Vec::new();
        let mut last_d = 0isize;

        'outer: for d in 0..=max {
            let lo = -d - 1;
            let hi = d + 1;
            let start = (lo + offset) as usize;
            let end = (hi + offset) as usize;
            trace.push(v[start..=end].to_vec());

            let mut k = -d;
            while k <= d {
                let idx = (k + offset) as usize;
                let mut x = if k == -d || (k != d && v[idx - 1] < v[idx + 1]) {
                    v[idx + 1]
                } else {
                    v[idx - 1] + 1
                };
                let mut y = x - k;
                while x < n && y < m && a[x as usize] == b[y as usize] {
                    x += 1;
                    y += 1;
                }
                v[idx] = x;
                if x >= n && y >= m {
                    last_d = d;
                    break 'outer;
                }
                k += 2;
            }
            if d >= MAX_EDITS {
                return None;
            }
        }

        let mut ops = Vec::with_capacity((n + m) as usize);
        let mut x = n;
        let mut y = m;
        for d in (0..=last_d).rev() {
            if d == 0 {
                while x > 0 && y > 0 && a[(x - 1) as usize] == b[(y - 1) as usize] {
                    ops.push(Op::Keep);
                    x -= 1;
                    y -= 1;
                }
                break;
            }
            let lo = -d - 1;
            let row = &trace[d as usize];
            let get = |k: isize| row[(k - lo) as usize];
            let k = x - y;
            let prev_k = if k == -d || (k != d && get(k - 1) < get(k + 1)) {
                k + 1
            } else {
                k - 1
            };
            let prev_x = get(prev_k);
            let prev_y = prev_x - prev_k;
            while x > prev_x && y > prev_y {
                ops.push(Op::Keep);
                x -= 1;
                y -= 1;
            }
            if x == prev_x {
                ops.push(Op::Ins);
                y -= 1;
            } else {
                ops.push(Op::Del);
                x -= 1;
            }
        }
        ops.reverse();
        Some(ops)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("fast-text-vcs-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn detection_prefers_jj_and_walks_up() {
        let dir = TempDir::new("detect");
        std::fs::create_dir_all(dir.path().join("project/.git")).unwrap();
        let nested = dir.path().join("project/src/deep");
        std::fs::create_dir_all(&nested).unwrap();
        let provider = detect(&nested).expect("git detected");
        assert_eq!(provider.name(), "git");

        std::fs::create_dir_all(dir.path().join("project/.jj")).unwrap();
        let provider = detect(&nested).expect("jj detected");
        assert_eq!(provider.name(), "jj");

        assert!(detect(dir.path()).is_none());
    }

    #[test]
    fn hunks_group_changed_rows() {
        let base = "a\nb\nc\nd\ne\n";
        let current = "a\nB\nc\nd\nE\nf\n";
        let found = hunks(base, current);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!((found[0].start, found[0].end), (1, 2));
        assert_eq!((found[0].base_start, found[0].base_end), (1, 2));
        assert_eq!((found[1].start, found[1].end), (4, 6));
        assert!(found[1].contains(5));
        assert!(!found[1].contains(6));
    }

    #[test]
    fn hunks_cover_insertions_and_deletions() {
        let inserted = hunks("a\nb\n", "a\nx\nb\n");
        assert_eq!(inserted.len(), 1);
        assert_eq!((inserted[0].start, inserted[0].end), (1, 2));
        assert_eq!((inserted[0].base_start, inserted[0].base_end), (1, 1));

        let deleted = hunks("a\nb\nc\n", "a\nc\n");
        assert_eq!(deleted.len(), 1);
        assert_eq!((deleted[0].start, deleted[0].end), (1, 1));
        assert_eq!((deleted[0].base_start, deleted[0].base_end), (1, 2));
    }

    #[test]
    fn marks_show_added_modified_and_deleted() {
        let marks = marks_from_diff("a\nb\nc\n", "a\nB\nc\nd\n");
        assert_eq!(marks.get(&1), Some(&LineMark::Modified));
        assert_eq!(marks.get(&3), Some(&LineMark::Added));

        let marks = marks_from_diff("a\nb\nc\n", "a\nc\n");
        assert_eq!(marks.get(&1), Some(&LineMark::Deleted));
        assert_eq!(LineMark::Added.as_char(), '+');
    }

    #[test]
    fn parses_git_status_entries() {
        let input = b" M src/a.rs\0?? new.txt\0A  added.rs\0D  gone.rs\0UU conflict.rs\0R  renamed.rs\0old.rs\0";
        let parsed = parse_git_status(input);
        assert_eq!(parsed[0], (PathBuf::from("src/a.rs"), FileStatus::Modified));
        assert_eq!(parsed[1], (PathBuf::from("new.txt"), FileStatus::Untracked));
        assert_eq!(parsed[2], (PathBuf::from("added.rs"), FileStatus::Added));
        assert_eq!(parsed[3], (PathBuf::from("gone.rs"), FileStatus::Deleted));
        assert_eq!(
            parsed[4],
            (PathBuf::from("conflict.rs"), FileStatus::Conflict)
        );
        assert_eq!(
            parsed[5],
            (PathBuf::from("renamed.rs"), FileStatus::Renamed)
        );
        assert_eq!(parsed.len(), 6, "the rename source is consumed");
    }

    #[test]
    fn parses_jj_summary_entries() {
        let text = "M src/a.rs\nA new.txt\nD old.txt\nR {from.rs => to.rs}\n";
        let parsed = parse_jj_summary(text);
        assert_eq!(parsed[0], (PathBuf::from("src/a.rs"), FileStatus::Modified));
        assert_eq!(parsed[1], (PathBuf::from("new.txt"), FileStatus::Added));
        assert_eq!(parsed[2], (PathBuf::from("old.txt"), FileStatus::Deleted));
        assert_eq!(parsed[3], (PathBuf::from("to.rs"), FileStatus::Renamed));

        let nested = parse_jj_summary("R src/{from.rs => to.rs}\n");
        assert_eq!(nested[0], (PathBuf::from("src/to.rs"), FileStatus::Renamed));
    }

    #[test]
    fn jj_rename_targets_expand_brace_syntax() {
        assert_eq!(jj_rename_target("{old.rs => new.rs}"), "new.rs");
        assert_eq!(jj_rename_target("src/{old.rs => new.rs}"), "src/new.rs");
        assert_eq!(jj_rename_target("a/{b => c}/d.rs"), "a/c/d.rs");
        assert_eq!(jj_rename_target("old.rs => new.rs"), "new.rs");
    }

    #[test]
    fn parses_log_records() {
        let text = "a1b2c3\u{1f}first\u{1f}Ada\u{1f}2 days ago\u{1e}\nd4e5f6\u{1f}second\u{1f}Bob\u{1f}now\u{1e}";
        let log = parse_log(text);
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].id, "a1b2c3");
        assert_eq!(log[0].summary, "first");
        assert_eq!(log[0].author, "Ada");
        assert_eq!(log[0].when, "2 days ago");
    }

    #[test]
    fn git_provider_reads_status_base_and_log() {
        if !git_available() {
            return;
        }
        let dir = TempDir::new("git");
        assert!(git(dir.path(), &["init", "-q"]));
        // Commit through the provider without relying on the machine's
        // global git identity (CI runners have none).
        assert!(git(
            dir.path(),
            &["config", "user.email", "test@example.com"]
        ));
        assert!(git(dir.path(), &["config", "user.name", "Test User"]));
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        assert!(git(dir.path(), &["add", "a.txt"]));
        assert!(git(dir.path(), &["commit", "-q", "-m", "initial"]));

        let provider = GitProvider::new(dir.path().to_path_buf());
        assert!(!provider.head_label().unwrap().is_empty());

        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "fresh\n").unwrap();
        let status = provider.status().unwrap();
        assert!(status.contains(&(PathBuf::from("a.txt"), FileStatus::Modified)));
        assert!(status.contains(&(PathBuf::from("b.txt"), FileStatus::Untracked)));

        assert_eq!(
            provider
                .file_base_content(&dir.path().join("a.txt"))
                .unwrap(),
            "one\n"
        );
        let log = provider.log(5).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].summary, "initial");

        provider.commit("second commit").unwrap();
        let status = provider.status().unwrap();
        assert!(
            !status
                .iter()
                .any(|(p, st)| p == Path::new("a.txt") && *st == FileStatus::Modified),
            "the tracked change is committed: {status:?}"
        );
        assert!(status.contains(&(PathBuf::from("b.txt"), FileStatus::Untracked)));
        assert_eq!(provider.log(5).unwrap()[0].summary, "second commit");
    }

    #[test]
    fn relative_paths_use_forward_slashes() {
        let dir = TempDir::new("relative");
        let provider = GitProvider::new(dir.path().to_path_buf());
        let nested = dir.path().join("src");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("a.rs"), "").unwrap();
        assert_eq!(provider.relative(&nested.join("a.rs")).unwrap(), "src/a.rs");
    }
}

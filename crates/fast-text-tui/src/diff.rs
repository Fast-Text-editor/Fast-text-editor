//! Line-based diffing for the in-editor "Git: Diff file" view.
//!
//! The diff is computed in-process (against the git index) so unsaved edits
//! show up immediately. It trims common leading/trailing lines before running
//! Myers' O(ND) shortest-edit-script algorithm, which keeps typical source-file
//! diffs fast and small; pathological files fall back to a block replace.

use std::path::PathBuf;

/// How a row relates the old and new versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineTag {
    /// Identical on both sides.
    Context,
    /// Only present on the new side.
    Added,
    /// Only present on the old side.
    Removed,
    /// Present on both sides but different.
    Modified,
}

/// One aligned row: an old line, a new line, or a pair of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRow {
    pub tag: LineTag,
    /// 1-based number and text on the old side.
    pub left: Option<(usize, String)>,
    /// 1-based number and text on the new side.
    pub right: Option<(usize, String)>,
}

/// Which layout the diff popup uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffMode {
    /// One column, with `-`/`+` prefixes.
    #[default]
    Unified,
    /// Two columns separated by a resizable divider.
    SideBySide,
}

impl DiffMode {
    pub fn label(self) -> &'static str {
        match self {
            DiffMode::Unified => "unified",
            DiffMode::SideBySide => "side-by-side",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            DiffMode::Unified => DiffMode::SideBySide,
            DiffMode::SideBySide => DiffMode::Unified,
        }
    }
}

/// An open diff popup.
#[derive(Debug, Clone)]
pub struct DiffView {
    /// The file being compared.
    pub path: PathBuf,
    /// Human-readable title (usually the file name).
    pub title: String,
    pub rows: Vec<DiffRow>,
    pub mode: DiffMode,
    /// Fraction of the body given to the left column in side-by-side mode.
    pub ratio: f64,
    /// First visible row.
    pub scroll: usize,
    pub added: usize,
    pub removed: usize,
    /// Set when the file is not tracked yet; shown in the header.
    pub note: Option<String>,
}

impl DiffView {
    /// Total number of changed rows (modified counts once).
    pub fn changes(&self) -> usize {
        self.added + self.removed
    }

    /// Clamps the scroll offset to the row count.
    pub fn clamp_scroll(&mut self, visible_rows: usize) {
        let max = self.rows.len().saturating_sub(visible_rows);
        self.scroll = self.scroll.min(max);
    }
}

/// Builds aligned diff rows from old and new text.
pub fn diff_rows(old: &str, new: &str) -> Vec<DiffRow> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();

    // Trimming identical head and tail keeps Myers focused on the real change.
    let mut prefix = 0;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < a.len().saturating_sub(prefix)
        && suffix < b.len().saturating_sub(prefix)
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

    let mut rows = Vec::with_capacity(prefix + ops.len() + suffix);
    let mut old_no = 1;
    let mut new_no = 1;

    for i in 0..prefix {
        rows.push(DiffRow {
            tag: LineTag::Context,
            left: Some((old_no, a[i].to_string())),
            right: Some((new_no, b[i].to_string())),
        });
        old_no += 1;
        new_no += 1;
    }

    let mut deletes: Vec<(usize, String)> = Vec::new();
    let mut inserts: Vec<(usize, String)> = Vec::new();
    let mut ai = prefix;
    let mut bi = prefix;
    for op in ops {
        match op {
            Op::Keep => {
                flush(&mut deletes, &mut inserts, &mut rows);
                rows.push(DiffRow {
                    tag: LineTag::Context,
                    left: Some((old_no, a[ai].to_string())),
                    right: Some((new_no, b[bi].to_string())),
                });
                ai += 1;
                bi += 1;
                old_no += 1;
                new_no += 1;
            }
            Op::Del => {
                deletes.push((old_no, a[ai].to_string()));
                ai += 1;
                old_no += 1;
            }
            Op::Ins => {
                inserts.push((new_no, b[bi].to_string()));
                bi += 1;
                new_no += 1;
            }
        }
    }
    flush(&mut deletes, &mut inserts, &mut rows);

    for i in 0..suffix {
        let old_idx = a.len() - suffix + i;
        let new_idx = b.len() - suffix + i;
        rows.push(DiffRow {
            tag: LineTag::Context,
            left: Some((old_no, a[old_idx].to_string())),
            right: Some((new_no, b[new_idx].to_string())),
        });
        old_no += 1;
        new_no += 1;
    }

    rows
}

/// Pairs a pending block of deletions and insertions into modified rows.
fn flush(
    deletes: &mut Vec<(usize, String)>,
    inserts: &mut Vec<(usize, String)>,
    rows: &mut Vec<DiffRow>,
) {
    let count = deletes.len().max(inserts.len());
    for i in 0..count {
        let left = deletes.get(i).cloned();
        let right = inserts.get(i).cloned();
        let tag = match (&left, &right) {
            (Some(_), Some(_)) => LineTag::Modified,
            (Some(_), None) => LineTag::Removed,
            (None, Some(_)) => LineTag::Added,
            (None, None) => continue,
        };
        rows.push(DiffRow { tag, left, right });
    }
    deletes.clear();
    inserts.clear();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Keep,
    Del,
    Ins,
}

/// Myers' shortest edit script over the trimmed middle section.
///
/// Returns `None` when the edit distance grows past [`MAX_EDITS`] so a huge,
/// mostly-different file degrades to a block replace instead of blowing up.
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
        // Snapshot the reachable band, including neighbours, for backtracking.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(rows: &[DiffRow]) -> Vec<LineTag> {
        rows.iter().map(|r| r.tag).collect()
    }

    #[test]
    fn identical_text_has_one_context_row_per_line() {
        let rows = diff_rows("a\nb\nc\n", "a\nb\nc\n");
        assert_eq!(tags(&rows), vec![LineTag::Context; 3]);
        assert_eq!(rows[0].left, Some((1, "a".into())));
        assert_eq!(rows[2].right, Some((3, "c".into())));
    }

    #[test]
    fn changed_line_becomes_a_modified_pair() {
        let rows = diff_rows("a\nold\nc\n", "a\nnew\nc\n");
        assert_eq!(
            tags(&rows),
            vec![LineTag::Context, LineTag::Modified, LineTag::Context]
        );
        assert_eq!(rows[1].left.as_ref().unwrap().1, "old");
        assert_eq!(rows[1].right.as_ref().unwrap().1, "new");
    }

    #[test]
    fn insertions_and_deletions_keep_line_numbers() {
        let rows = diff_rows("a\nc\n", "a\nb\nc\n");
        assert_eq!(
            tags(&rows),
            vec![LineTag::Context, LineTag::Added, LineTag::Context]
        );
        assert_eq!(rows[1].right, Some((2, "b".into())));
        assert_eq!(rows[2].right, Some((3, "c".into())));

        let rows = diff_rows("a\nb\nc\n", "a\nc\n");
        assert_eq!(
            tags(&rows),
            vec![LineTag::Context, LineTag::Removed, LineTag::Context]
        );
        assert_eq!(rows[1].left, Some((2, "b".into())));
    }

    #[test]
    fn empty_old_side_marks_everything_added() {
        let rows = diff_rows("", "one\ntwo\n");
        assert_eq!(tags(&rows), vec![LineTag::Added; 2]);
        assert_eq!(rows[0].right, Some((1, "one".into())));
    }

    #[test]
    fn unbalanced_blocks_still_align() {
        let rows = diff_rows("a\nx\ny\nz\nb\n", "a\nq\nb\n");
        // The 3 deletions and 1 insertion pair into one modified row plus two
        // removals, then the trailing context.
        assert_eq!(rows.first().unwrap().tag, LineTag::Context);
        assert_eq!(rows.last().unwrap().tag, LineTag::Context);
        assert_eq!(rows.last().unwrap().right, Some((3, "b".into())));
    }
}

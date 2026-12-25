//! Project-wide literal search ("find in files").
//!
//! A dependency-free recursive scan rooted at the explorer's folder. It skips
//! dot-directories, a small set of well-known heavy directories (`target`,
//! `node_modules`, …), binary-looking files, and anything above a size cap, so
//! it stays responsive on real projects without pulling in a walker crate.

use std::path::{Path, PathBuf};

/// Files larger than this are skipped (they are almost never source text).
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Total matches collected before the scan stops.
pub const MAX_RESULTS: usize = 2000;
/// Matches recorded per file before moving on.
pub const MAX_PER_FILE: usize = 200;
/// How deep the walk descends.
const MAX_DEPTH: usize = 32;

/// Directories never descended into.
const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "target",
    "node_modules",
    "dist",
    "build",
    "vendor",
    "__pycache__",
    ".venv",
    "venv",
    ".idea",
    ".vscode",
];

/// One matching line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMatch {
    pub path: PathBuf,
    /// 0-based line number.
    pub line: usize,
    /// 0-based character column of the match within the line.
    pub col: usize,
    /// The full text of the matching line, trimmed of trailing whitespace.
    pub text: String,
}

/// Whether a directory should be skipped.
fn skip_dir(name: &str) -> bool {
    name.starts_with('.') || SKIP_DIRS.contains(&name)
}

/// Whether a file looks binary (a NUL byte in its first few kilobytes).
fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|&b| b == 0)
}

/// Searches every file under `root` for `query`, returning matching lines.
///
/// Matching is literal; `case_sensitive` chooses whether case matters. Results
/// are ordered by path and then by line.
///
/// When `rg` (ripgrep) is available it is used, which respects `.gitignore`
/// and is dramatically faster on real projects. The dependency-free walker
/// below remains as a fallback for machines without ripgrep.
pub fn find(root: &Path, query: &str, case_sensitive: bool) -> Vec<FileMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    if let Some(hits) = find_with_ripgrep(root, query, case_sensitive) {
        return hits;
    }
    let mut files = Vec::new();
    walk(root, 0, &mut files);
    files.sort();
    matches_in_files(&files, query, case_sensitive)
}

/// Runs `rg --json` and converts its match events into [`FileMatch`]es.
///
/// Returns `None` when ripgrep could not be spawned, so the caller can fall
/// back to the built-in walker.
fn find_with_ripgrep(root: &Path, query: &str, case_sensitive: bool) -> Option<Vec<FileMatch>> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let root = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(root)
    };

    let mut cmd = Command::new("rg");
    cmd.arg("--json")
        .arg("--no-messages")
        // ripgrep 16 requires a git repository before it honours .gitignore
        // unless this flag is passed; the built-in walker makes no such
        // distinction, so keep both backends consistent.
        .arg("--no-require-git")
        .arg("--max-count")
        .arg(MAX_PER_FILE.to_string())
        .arg("--max-columns")
        .arg("1000")
        .arg("--max-filesize")
        .arg(MAX_FILE_BYTES.to_string());
    if case_sensitive {
        cmd.arg("--case-sensitive");
    } else {
        cmd.arg("--ignore-case");
    }
    // Keep the same directory skips as the built-in walker even when the
    // project has no .gitignore of its own.
    for dir in SKIP_DIRS {
        cmd.arg("--glob").arg(format!("!**/{dir}/**"));
    }
    cmd.arg("--").arg(query).arg(&root);

    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut out = Vec::new();
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if event.get("type").and_then(|t| t.as_str()) != Some("match") {
            continue;
        }
        let Some(data) = event.get("data") else {
            continue;
        };
        let Some(path) = data
            .get("path")
            .and_then(|p| p.get("text"))
            .and_then(|t| t.as_str())
        else {
            continue;
        };
        let Some(line_no) = data.get("line_number").and_then(|n| n.as_u64()) else {
            continue;
        };
        let Some(text) = data
            .get("lines")
            .and_then(|l| l.get("text"))
            .and_then(|t| t.as_str())
        else {
            continue;
        };
        let text = text.trim_end_matches(['\n', '\r']).to_string();
        let byte_col = data
            .get("submatches")
            .and_then(|s| s.get(0))
            .and_then(|m| m.get("start"))
            .and_then(|s| s.as_u64())
            .unwrap_or(0) as usize;
        let col = text
            .get(..byte_col)
            .map_or_else(|| text.chars().count(), |head| head.chars().count());
        out.push(FileMatch {
            path: PathBuf::from(path),
            line: line_no.saturating_sub(1) as usize,
            col,
            text,
        });
        if out.len() >= MAX_RESULTS {
            let _ = child.kill();
            break;
        }
    }
    let _ = child.wait();
    Some(out)
}

/// Collects candidate files under `dir`, honouring the skip rules.
fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(reader) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in reader.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if !skip_dir(&name) {
                dirs.push(entry.path());
            }
        } else if file_type.is_file() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() && meta.len() <= MAX_FILE_BYTES {
                    out.push(entry.path());
                }
            }
        }
    }
    dirs.sort();
    for dir in dirs {
        walk(&dir, depth + 1, out);
    }
}

/// Scans `files` for `query`, stopping at the result caps.
fn matches_in_files(files: &[PathBuf], query: &str, case_sensitive: bool) -> Vec<FileMatch> {
    let needle = if case_sensitive {
        query.to_string()
    } else {
        query.to_lowercase()
    };
    let mut out = Vec::new();
    'files: for path in files {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if looks_binary(&bytes) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let mut per_file = 0;
        for (line_no, line) in text.lines().enumerate() {
            let hay = if case_sensitive {
                line.to_string()
            } else {
                line.to_lowercase()
            };
            let Some(byte_col) = hay.find(&needle) else {
                continue;
            };
            let col = line[..byte_col].chars().count();
            out.push(FileMatch {
                path: path.clone(),
                line: line_no,
                col,
                text: line.trim_end().to_string(),
            });
            per_file += 1;
            if out.len() >= MAX_RESULTS {
                break 'files;
            }
            if per_file >= MAX_PER_FILE {
                continue 'files;
            }
        }
    }
    out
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
            let dir = std::env::temp_dir().join(format!("ft-fif-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, rel: &str, contents: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn finds_matching_lines_with_line_and_column() {
        let dir = TempDir::new();
        dir.write("src/a.rs", "one\nlet needle = 1;\n");
        let hits = find(dir.path(), "needle", true);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[0].col, 4);
        assert_eq!(hits[0].text, "let needle = 1;");
    }

    #[test]
    fn case_insensitive_by_default() {
        let dir = TempDir::new();
        dir.write("a.txt", "Needle\nneedle\nNEEDLE\n");
        assert_eq!(find(dir.path(), "needle", false).len(), 3);
        assert_eq!(find(dir.path(), "needle", true).len(), 1);
    }

    #[test]
    fn skips_heavy_and_dot_directories() {
        let dir = TempDir::new();
        dir.write("src/a.rs", "needle\n");
        dir.write("target/b.rs", "needle\n");
        dir.write("node_modules/c.js", "needle\n");
        dir.write(".git/d", "needle\n");
        let hits = find(dir.path(), "needle", true);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, dir.path().join("src/a.rs"));
    }

    #[test]
    fn skips_binary_files() {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("blob.bin"), b"needle\0needle").unwrap();
        dir.write("note.txt", "needle\n");
        let hits = find(dir.path(), "needle", true);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, dir.path().join("note.txt"));
    }

    #[test]
    fn columns_count_characters_not_bytes() {
        let dir = TempDir::new();
        dir.write("u.txt", "héllo wörld needle\n");
        let hits = find(dir.path(), "needle", true);
        assert_eq!(hits[0].col, 12);
        assert_eq!(hits[0].text, "héllo wörld needle");
    }

    #[test]
    fn ripgrep_honours_gitignore_when_available() {
        let has_rg = std::process::Command::new("rg")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !has_rg {
            return;
        }
        let dir = TempDir::new();
        dir.write(".gitignore", "ignored.txt\n");
        dir.write("ignored.txt", "needle\n");
        dir.write("kept.txt", "needle\n");
        let hits = find(dir.path(), "needle", true);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].path.ends_with("kept.txt"));
    }

    #[test]
    fn a_missing_root_yields_no_results() {
        assert!(find(Path::new("/definitely/not/here"), "x", true).is_empty());
    }
}

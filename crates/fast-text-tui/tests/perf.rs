//! Performance smoke tests. These are `#[ignore]`d so the normal test matrix
//! stays fast; CI runs them explicitly (`cargo test --test perf -- --ignored`)
//! with generous ceilings that only catch catastrophic regressions.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fast_text_syntax::LanguageId;
use fast_text_tui::app::{App, Editor};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ft-perf-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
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

#[test]
#[ignore = "performance smoke test"]
fn highlighting_fifty_thousand_lines_stays_bounded() {
    let text = (0..50_000)
        .map(|i| format!("fn f{i}() {{ let value = {i}; }}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut app = App::new(vec![]);
    app.set_terminal_size(100, 40);
    app.editors[0] = Editor::from_text(&text, LanguageId::Rust);

    let started = Instant::now();
    let mut calls = 0;
    while !app.editor().highlight_ready(49_999) {
        app.editor_mut().step_highlight_to(49_999, 4000);
        calls += 1;
        assert!(calls < 1000, "highlighting did not converge");
    }
    let elapsed = started.elapsed();
    println!("highlight 50k lines: {elapsed:?} over {calls} bounded steps");
    assert!(
        elapsed < Duration::from_secs(30),
        "highlighting regressed: {elapsed:?}"
    );
}

#[test]
#[ignore = "performance smoke test"]
fn find_in_files_over_a_medium_tree() {
    let dir = TempDir::new("search");
    for file in 0..800 {
        let mut body = String::new();
        for line in 0..40 {
            if line == 7 && file % 10 == 0 {
                body.push_str("the-needle-is-here\n");
            } else {
                body.push_str(&format!("filler line {line} of file {file}\n"));
            }
        }
        fs::write(dir.path().join(format!("file{file}.txt")), body).unwrap();
    }

    let started = Instant::now();
    let hits = fast_text_tui::find_in_files::find(dir.path(), "the-needle-is-here", false);
    let elapsed = started.elapsed();
    println!("find in 800 files: {elapsed:?}, {} hits", hits.len());
    assert_eq!(hits.len(), 80, "each tenth file should match once");
    assert!(
        elapsed < Duration::from_secs(15),
        "workspace search regressed: {elapsed:?}"
    );
}

#[test]
#[ignore = "performance smoke test"]
fn diffing_twenty_thousand_lines() {
    let old = (0..20_000)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let new = (0..20_000)
        .map(|i| {
            if i % 500 == 250 {
                format!("changed {i}")
            } else {
                format!("line {i}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let started = Instant::now();
    let rows = fast_text_tui::diff::diff_rows(&old, &new);
    let elapsed = started.elapsed();
    println!("diff 20k lines: {elapsed:?}, {} rows", rows.len());
    assert!(
        rows.iter()
            .any(|r| r.tag == fast_text_tui::diff::LineTag::Modified),
        "expected some changed rows"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "diffing regressed: {elapsed:?}"
    );
}

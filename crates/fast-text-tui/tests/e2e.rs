//! End-to-end tests that drive the real `App` with simulated key presses and
//! render it through ratatui's `TestBackend`, closely mirroring ttt's
//! sim-screen harness.

use std::fs;
use std::path::{Path, PathBuf};

use fast_text_tui::app::App;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ft-e2e-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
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

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn alt(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        let code = if ch == '\n' {
            KeyCode::Enter
        } else {
            KeyCode::Char(ch)
        };
        app.handle_key(key(code));
    }
}

fn render(app: &mut App, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| fast_text_tui::ui::draw(app, frame))
        .unwrap();
    format!("{}", terminal.backend())
}

fn blank_app() -> App {
    let mut app = App::new(vec![]);
    app.set_terminal_size(100, 30);
    // Clear the welcome buffer and leave the caret at the top.
    app.handle_key(ctrl('a'));
    app.handle_key(key(KeyCode::Backspace));
    app
}

#[test]
fn opens_a_file_edits_it_and_saves_with_ctrl_s() {
    let dir = TempDir::new("save");
    let file = dir.path().join("note.txt");
    fs::write(&file, "old contents").unwrap();

    let mut app = App::new(vec![file.clone()]);
    app.set_terminal_size(80, 24);
    app.handle_key(ctrl('a'));
    app.handle_key(key(KeyCode::Backspace));
    type_text(&mut app, "hello\nworld");
    app.handle_key(ctrl('s'));

    assert_eq!(fs::read_to_string(&file).unwrap(), "hello\nworld");
    assert!(
        !app.editor().doc.is_dirty(),
        "save should clear the dirty flag"
    );

    let out = render(&mut app, 80, 24);
    assert!(out.contains("hello") && out.contains("world"), "{out}");
}

#[test]
fn split_layout_renders_both_buffers_and_a_divider() {
    let dir = TempDir::new("split");
    let a = dir.path().join("a.rs");
    let b = dir.path().join("b.txt");
    fs::write(&a, "fn alpha() {}\n").unwrap();
    fs::write(&b, "beta buffer\n").unwrap();

    let mut app =
        App::with_config_and_layout(vec![a, b], fast_text_tui::config::Config::default(), true);
    app.set_terminal_size(100, 30);
    let out = render(&mut app, 100, 30);
    assert!(out.contains("fn alpha"), "{out}");
    assert!(out.contains("beta buffer"), "{out}");
    assert!(out.contains('│'), "missing split divider:\n{out}");
}

#[test]
fn find_prompt_moves_the_caret_to_the_match() {
    let mut app = blank_app();
    type_text(&mut app, "alpha\nbeta\ngamma");
    app.editor_mut().doc.set_cursor(0);

    app.handle_key(KeyEvent::new(
        KeyCode::Char('f'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ));
    type_text(&mut app, "gamma");
    app.handle_key(key(KeyCode::Enter));

    assert_eq!(app.editor().doc.cursor_position().line, 2);
}

#[test]
fn folding_from_the_keyboard_hides_the_block_on_screen() {
    let mut app = blank_app();
    app.editor_mut()
        .doc
        .insert_str("outer\n    hidden-line\nvisible-tail");
    app.editor_mut().doc.set_cursor(0);

    app.handle_key(alt('z'));
    let out = render(&mut app, 100, 30);
    assert!(out.contains("outer"), "{out}");
    assert!(!out.contains("hidden-line"), "fold leaked:\n{out}");
    assert!(out.contains("visible-tail"), "{out}");
}

#[test]
fn command_palette_can_open_the_diff_popup_in_a_repo() {
    let has_git = std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_git {
        return;
    }
    let dir = TempDir::new("diff");
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap()
    };
    assert!(git(&["init", "-q"]).status.success());
    let file = dir.path().join("code.txt");
    fs::write(&file, "one\ntwo\nthree\n").unwrap();
    assert!(git(&["add", "code.txt"]).status.success());
    let commit = std::process::Command::new("git")
        .args([
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "-m",
            "initial",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(commit.status.success());

    let mut app = App::new(vec![file]);
    app.set_terminal_size(100, 30);
    assert!(app.run_command("Git: Diff file"));
    let out = render(&mut app, 100, 30);
    assert!(out.contains("added") && out.contains("removed"), "{out}");
    assert!(out.contains("code.txt"), "{out}");
}

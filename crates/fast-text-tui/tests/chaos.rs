//! A deterministic "chaos monkey" that throws random keys at the editor and
//! renders periodically. It asserts the buffer invariants still hold and that
//! no key sequence makes the UI panic.

use fast_text_tui::app::App;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;

/// Tiny xorshift so the run is reproducible without pulling in `rand`.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[(self.next() as usize) % items.len()]
    }
}

fn random_key(rng: &mut Rng) -> KeyEvent {
    const CHARS: &[char] = &[
        'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o', 'p', 'q', 'r',
        's', 't', 'u', 'v', 'w', 'x', 'y', 'z', '0', '1', ' ', '\t', '/', '.', '(', ')', '{', '}',
        '\n',
    ];
    const CODES: &[KeyCode] = &[
        KeyCode::Up,
        KeyCode::Down,
        KeyCode::Left,
        KeyCode::Right,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Backspace,
        KeyCode::Delete,
        KeyCode::Enter,
        KeyCode::Tab,
        KeyCode::Esc,
        KeyCode::F(1),
        KeyCode::F(3),
    ];
    const CTRLS: &[char] = &[
        'a', 'c', 'x', 'v', 's', 'f', 'h', 'g', 'l', 'n', 'z', 'y', 'd', '/', 'p',
    ];
    const ALTS: &[char] = &[
        'z', 'Z', 'X', 'r', 'h', 'm', 'v', 'n', 'o', 'f', '1', '2', '3',
    ];

    match rng.next() % 8 {
        0 => KeyEvent::new(KeyCode::Char(rng.pick(CHARS)), KeyModifiers::NONE),
        1 => KeyEvent::new(rng.pick(CODES), KeyModifiers::NONE),
        2 => KeyEvent::new(rng.pick(CODES), KeyModifiers::SHIFT),
        3 => KeyEvent::new(KeyCode::Char(rng.pick(CTRLS)), KeyModifiers::CONTROL),
        4 => KeyEvent::new(KeyCode::Char(rng.pick(ALTS)), KeyModifiers::ALT),
        5 => KeyEvent::new(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        6 => KeyEvent::new(KeyCode::Char(rng.pick(CHARS)), KeyModifiers::SHIFT),
        _ => KeyEvent::new(KeyCode::Char(rng.pick(CHARS)), KeyModifiers::NONE),
    }
}

fn render(app: &mut App) {
    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| fast_text_tui::ui::draw(app, frame))
        .unwrap();
}

#[test]
fn two_thousand_random_keys_never_break_the_editor() {
    let mut app = App::new(vec![]);
    app.set_terminal_size(100, 30);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);

    for i in 0..2000 {
        let event = random_key(&mut rng);
        app.handle_key(event);
        app.should_quit = false;

        let ed = app.editor();
        let max = ed.doc.buffer().max_char_idx();
        assert!(
            ed.doc.cursor() <= max,
            "cursor {} past end {} after event {:?} (iteration {i})",
            ed.doc.cursor(),
            max,
            event
        );
        assert!(ed.doc.buffer().len_lines() >= 1);

        if i % 25 == 0 {
            render(&mut app);
        }
    }
    render(&mut app);
}

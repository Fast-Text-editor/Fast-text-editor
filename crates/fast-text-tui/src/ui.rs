use fast_text_lsp::Severity;
use fast_text_plugin::{Capabilities, KeySpec};
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, Gauge, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, EditorHit, PaneLayout, Prompt, SplitDirection, TabHit};
use crate::debug::Section;
use crate::plugin_manager::ManagerTab;
use crate::terminal::Cell;

const TAB_WIDTH: usize = 4;

/// Color for a diagnostic severity.
fn severity_color(app: &App, severity: Severity) -> Color {
    match severity {
        Severity::Error => app.theme.error,
        Severity::Warning => app.theme.warning,
        Severity::Information | Severity::Hint => app.theme.status_accent,
    }
}

/// Draws the whole application.
pub fn draw(app: &mut App, frame: &mut Frame) {
    let area = frame.area();

    // Paint the themed background first.
    frame.buffer_mut().set_style(
        area,
        Style::default()
            .bg(app.theme.background)
            .fg(app.theme.foreground),
    );

    let show_tabs = app.editors.len() > 1 && !app.focus_mode;
    let show_console = app.console_visible && !app.focus_mode;
    let show_sidebar = app.sidebar.visible() && !app.focus_mode;
    let prompt_active = app.prompt.is_active();

    let mut constraints = Vec::new();
    constraints.push(Constraint::Length(1)); // top bar
    if show_tabs {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Min(1));
    if show_console {
        constraints.push(Constraint::Length(10)); // console panel
    }
    constraints.push(Constraint::Length(1));
    if prompt_active {
        constraints.push(Constraint::Length(1));
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let mut idx = 0;
    draw_top_bar(app, frame, chunks[idx]);
    idx += 1;
    if show_tabs {
        draw_tabs(app, frame, chunks[idx]);
        idx += 1;
    }
    let content = chunks[idx];
    idx += 1;
    let mut console_area: Option<Rect> = None;
    if show_console {
        let area = chunks[idx];
        idx += 1;
        draw_console(app, frame, area);
        console_area = Some(area);
    }
    let status = chunks[idx];
    idx += 1;
    // Remember the panel's rectangle so mouse wheel/clicks can scroll it.
    app.console_area = console_area;

    // The folder explorer, when visible, claims a column on the left.
    let editor_area = if show_sidebar {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(sidebar_width(content.width)),
                Constraint::Min(1),
            ])
            .split(content);
        draw_sidebar(app, frame, cols[0]);
        cols[1]
    } else {
        content
    };

    app.viewport_rows = editor_area.height;
    app.viewport_cols = editor_area.width.saturating_sub(gutter_width(app));
    app.editor_area = editor_area;
    app.editor_hits.clear();

    let focused = app.active;
    let panes = app.panes.clone();
    draw_panes(app, frame, &panes, editor_area);
    if let Some(hit) = app.editor_hits.iter().find(|hit| hit.editor == focused) {
        app.editor_area = hit.area;
    }
    draw_status(app, frame, status);

    if prompt_active {
        draw_prompt(app, frame, chunks[idx]);
        draw_command_palette(app, frame, chunks[idx]);
        draw_language_palette(app, frame, chunks[idx]);
        draw_file_palette(app, frame, chunks[idx]);
    }

    draw_completion(app, frame, editor_area);

    if app.picker.is_open() {
        draw_picker(app, frame, area);
    }

    if app.diff.is_some() {
        draw_diff(app, frame, area);
    }

    if app.debug_ui.open && app.debug.is_some() && app.diff.is_none() {
        draw_debug_panel(app, frame, area);
    }

    if app.show_help {
        draw_help(app, frame, area);
    }

    if app.plugin_manager.is_open() {
        draw_plugin_manager(app, frame, area);
    }

    // The self-update modal sits on top of everything.
    if app.update.is_dialog_open() {
        draw_update_dialog(app, frame, area);
    }

    // The language-server install prompt is modal as well.
    if app.lsp_install.is_dialog_open() {
        draw_lsp_install_dialog(app, frame, area);
    }

    // The console owns the cursor when it is focused, but it is drawn before
    // the editor (which also places the cursor), so do it last. Modals and the
    // command prompt win over the panel.
    if let Some(console_area) = console_area {
        let modal_open = app.picker.is_open()
            || app.diff.is_some()
            || app.show_help
            || app.plugin_manager.is_open()
            || app.update.is_dialog_open()
            || app.lsp_install.is_dialog_open()
            || prompt_active;
        if !modal_open {
            place_console_cursor(app, frame, console_area);
        }
    }
}

/// Width of the explorer column, kept reasonable on narrow terminals.
fn sidebar_width(width: u16) -> u16 {
    let preferred = (width / 4).clamp(18, 36);
    preferred.min(width.saturating_sub(10))
}

/// Renders the folder explorer tree.
fn draw_sidebar(app: &mut App, frame: &mut Frame, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let focused = app.sidebar.focused();
    let border_color = if focused {
        app.theme.status_accent
    } else {
        app.theme.gutter
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(Span::styled(
            format!(" {} ", app.sidebar.title()),
            Style::default()
                .fg(app.theme.foreground)
                .add_modifier(Modifier::BOLD),
        ))
        .style(Style::default().bg(app.theme.status_bg));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    // While the create prompt is open it claims the panel's last row.
    let (list_area, prompt_area) = if app.sidebar.is_creating() && inner.height > 1 {
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(inner);
        (split[0], Some(split[1]))
    } else {
        (inner, None)
    };
    app.sidebar.set_view_height(list_area.height as usize);
    app.sidebar.set_area(area, list_area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if let Some(error) = app.sidebar.error().map(str::to_owned) {
        frame.render_widget(
            Paragraph::new(Line::from(format!(" {error}")))
                .style(Style::default().fg(app.theme.error).bg(app.theme.status_bg)),
            inner,
        );
        return;
    }

    let selected = app.sidebar.selected();
    let scroll = app.sidebar.scroll();
    let rows = list_area.height as usize;
    let mut lines: Vec<Line> = Vec::new();
    for (i, entry) in app
        .sidebar
        .entries()
        .iter()
        .enumerate()
        .skip(scroll)
        .take(rows)
    {
        let is_selected = i == selected;
        let bg = if is_selected {
            app.theme.selection
        } else {
            app.theme.status_bg
        };
        let indent = "  ".repeat(entry.depth);
        let marker = if entry.is_dir {
            if entry.expanded {
                "▾ "
            } else {
                "▸ "
            }
        } else {
            "  "
        };
        let name_style = if entry.is_dir {
            Style::default()
                .fg(app.theme.status_accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(app.theme.foreground)
        };
        let mut spans = vec![
            Span::styled(
                format!(" {indent}{marker}"),
                Style::default().fg(app.theme.gutter).bg(bg),
            ),
            Span::styled(entry.name.clone(), name_style.bg(bg)),
        ];
        if !entry.is_dir {
            if let Some(status) = app.vcs.status_for(&entry.path) {
                let color = match status {
                    fast_text_vcs::FileStatus::Added | fast_text_vcs::FileStatus::Untracked => {
                        app.theme.status_accent
                    }
                    fast_text_vcs::FileStatus::Deleted | fast_text_vcs::FileStatus::Conflict => {
                        app.theme.error
                    }
                    fast_text_vcs::FileStatus::Renamed => app.theme.tab_active,
                    fast_text_vcs::FileStatus::Modified => app.theme.warning,
                };
                spans.push(Span::styled(
                    format!(" {}", status.badge()),
                    Style::default().fg(color).bg(bg),
                ));
            }
        }
        lines.push(Line::from(spans).style(Style::default().bg(bg)));
    }
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(app.theme.status_bg)),
        list_area,
    );

    // The inline new-file / new-folder prompt at the bottom of the panel.
    if let (Some(label), Some(row)) = (app.sidebar.create_label(), prompt_area) {
        let input = app.sidebar.create_input();
        let error = app.sidebar.create_error();
        let mut spans = vec![Span::styled(
            format!(" {label}: "),
            Style::default()
                .fg(app.theme.status_accent)
                .add_modifier(Modifier::BOLD),
        )];
        spans.push(Span::styled(
            input.to_string(),
            Style::default().fg(app.theme.foreground),
        ));
        // A visible cursor block after the typed name.
        spans.push(Span::styled(
            "▌",
            Style::default().fg(app.theme.status_accent),
        ));
        if let Some(error) = error {
            spans.push(Span::styled(
                format!("  {error}"),
                Style::default().fg(app.theme.error),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(app.theme.status_bg)),
            row,
        );
    }

    // Point the terminal cursor at the selected row while focused.
    if focused && prompt_area.is_none() {
        let row = selected.saturating_sub(scroll) as u16;
        if row < list_area.height {
            frame.set_cursor_position((list_area.x, list_area.y + row));
        }
    }
}

/// Renders the completion popup next to the cursor.
fn draw_completion(app: &App, frame: &mut Frame, content: Rect) {
    let Some(state) = &app.completion else {
        return;
    };
    if state.items.is_empty() || content.width == 0 || content.height == 0 {
        return;
    }

    let ed = app.editor();
    let pos = ed.doc.cursor_position();
    let cursor_row = pos.line.saturating_sub(ed.scroll_line) as u16;

    let height = 8u16.min(state.items.len() as u16).min(content.height);
    let mut y = content.y + cursor_row + 1;
    if y + height > content.y + content.height {
        y = (content.y + content.height).saturating_sub(height);
    }
    let width = 48u16.min(content.width);
    let popup = Rect {
        x: content.x,
        y,
        width,
        height,
    };

    let start = state
        .selected
        .saturating_sub((height as usize).saturating_sub(1));
    let lines: Vec<Line> = state
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(height as usize)
        .map(|(i, item)| {
            let selected = i == state.selected;
            let style = if selected {
                Style::default()
                    .bg(app.theme.selection)
                    .fg(app.theme.foreground)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .bg(app.theme.prompt_bg)
                    .fg(app.theme.foreground)
            };
            let detail = item.detail.as_deref().unwrap_or("");
            let label = format!(" {} {}  {}", item.kind_badge(), item.label, detail);
            Line::from(Span::styled(label, style))
        })
        .collect();

    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(app.theme.prompt_bg)),
        popup,
    );
}

/// Renders the list of matching commands above the minibuffer for `Ctrl+Shift+C`.
fn draw_command_palette(app: &App, frame: &mut Frame, prompt_area: Rect) {
    let Prompt::Command { input } = &app.prompt else {
        return;
    };
    let matches = app.command_matches(input);
    if matches.is_empty() {
        return;
    }
    let max_rows = matches.len().min(8) as u16;
    let height = max_rows.min(prompt_area.y);
    if height == 0 {
        return;
    }
    let width = prompt_area.width.min(50);
    let popup = Rect {
        x: prompt_area.x,
        y: prompt_area.y - height,
        width,
        height,
    };

    let lines: Vec<Line> = matches
        .iter()
        .take(height as usize)
        .enumerate()
        .map(|(i, title)| {
            let style = if i == 0 {
                Style::default()
                    .bg(app.theme.selection)
                    .fg(app.theme.foreground)
            } else {
                Style::default()
                    .bg(app.theme.prompt_bg)
                    .fg(app.theme.foreground)
            };
            Line::from(Span::styled(format!(" {title}"), style))
        })
        .collect();

    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(app.theme.prompt_bg)),
        popup,
    );
}

/// Renders the fuzzy file matches above the minibuffer (`Ctrl+P`).
fn draw_file_palette(app: &App, frame: &mut Frame, prompt_area: Rect) {
    let Prompt::FileFinder { input, selected } = &app.prompt else {
        return;
    };
    let hits = app.file_matches(input);
    if hits.is_empty() {
        return;
    }
    let height = (hits.len() as u16).min(prompt_area.y);
    if height == 0 {
        return;
    }
    let width = prompt_area.width.min(64);
    let popup = Rect {
        x: prompt_area.x,
        y: prompt_area.y - height,
        width,
        height,
    };

    let lines: Vec<Line> = hits
        .iter()
        .take(height as usize)
        .enumerate()
        .map(|(i, hit)| {
            let style = if i == *selected {
                Style::default()
                    .bg(app.theme.selection)
                    .fg(app.theme.foreground)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .bg(app.theme.prompt_bg)
                    .fg(app.theme.foreground)
            };
            Line::from(Span::styled(format!(" {}", hit.relative), style))
        })
        .collect();

    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(app.theme.prompt_bg)),
        popup,
    );
}

/// Renders the scrollable language picker above the minibuffer (`Ctrl+L`).
fn draw_language_palette(app: &App, frame: &mut Frame, prompt_area: Rect) {
    let Prompt::Language { input, selected } = &app.prompt else {
        return;
    };
    let matches = app.language_matches(input);
    if matches.is_empty() {
        return;
    }
    let max_rows = matches.len().min(12) as u16;
    let height = max_rows.min(prompt_area.y);
    if height == 0 {
        return;
    }
    let width = prompt_area.width.min(50);
    let popup = Rect {
        x: prompt_area.x,
        y: prompt_area.y - height,
        width,
        height,
    };

    // Keep the highlighted row inside the visible window.
    let start = selected.saturating_sub((height as usize).saturating_sub(1));
    let lines: Vec<Line> = matches
        .iter()
        .skip(start)
        .take(height as usize)
        .enumerate()
        .map(|(i, name)| {
            let real = start + i;
            let style = if real == *selected {
                Style::default()
                    .bg(app.theme.selection)
                    .fg(app.theme.foreground)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .bg(app.theme.prompt_bg)
                    .fg(app.theme.foreground)
            };
            Line::from(Span::styled(format!(" {name}"), style))
        })
        .collect();

    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(app.theme.prompt_bg)),
        popup,
    );
}

pub(crate) fn gutter_width(app: &App) -> u16 {
    let lines = app.editor().doc.buffer().len_lines().max(1);
    let digits = lines.to_string().len() as u16;
    // 1 marker column + line number + 1 trailing space.
    digits.max(3) + 2
}

fn draw_tabs(app: &mut App, frame: &mut Frame, area: Rect) {
    app.tab_hits.clear();
    let mut spans: Vec<Span> = Vec::new();
    let mut x = area.x;
    for (i, ed) in app.editors.iter().enumerate() {
        let dirty = if ed.doc.is_dirty() { " ●" } else { "" };
        let label = format!(" {} {}{} ", i + 1, ed.title(), dirty);
        let label_w = UnicodeWidthStr::width(label.as_str()) as u16;
        let style = if i == app.active {
            Style::default()
                .fg(app.theme.tab_active)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(app.theme.tab_inactive)
        };
        let close_style = if i == app.active {
            Style::default().fg(app.theme.tab_active)
        } else {
            Style::default().fg(app.theme.gutter)
        };
        spans.push(Span::styled(label, style));
        spans.push(Span::styled("✕", close_style));

        app.tab_hits.push(TabHit {
            index: i,
            label: Rect::new(x, area.y, label_w, 1),
            close: Rect::new(x + label_w, area.y, 1, 1),
        });
        x += label_w + 1;
        if x < area.x + area.width {
            spans.push(Span::raw(" "));
            x += 1;
        }
        if x >= area.x + area.width {
            break;
        }
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(
            Style::default()
                .bg(app.theme.status_bg)
                .fg(app.theme.status_fg),
        ),
        area,
    );
}

/// Draws a pane tree, recursively splitting the area along each node.
fn draw_panes(app: &mut App, frame: &mut Frame, layout: &PaneLayout, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    match layout {
        PaneLayout::Empty => {
            frame.buffer_mut().set_style(
                area,
                Style::default()
                    .bg(app.theme.background)
                    .fg(app.theme.foreground),
            );
        }
        PaneLayout::Leaf(index) => draw_editor_pane(app, frame, *index, area),
        PaneLayout::Split {
            direction,
            first,
            second,
            ratio,
        } => {
            let (left, right) = split_area(*direction, *ratio, area);
            draw_panes(app, frame, first, left);
            draw_panes(app, frame, second, right);
            draw_divider(app, frame, *direction, left, right, area);
        }
    }
}

/// Splits `area` into two adjacent rectangles with a one-cell gap for a
/// divider. The ratio is clamped so neither pane can disappear entirely.
fn split_area(direction: SplitDirection, ratio: f64, area: Rect) -> (Rect, Rect) {
    let ratio = ratio.clamp(0.1, 0.9);
    match direction {
        SplitDirection::Horizontal => {
            let first = (area.width as f64 * ratio).round() as u16;
            let first = first.clamp(1, area.width.saturating_sub(2).max(1));
            let second = area.width.saturating_sub(first + 1);
            (
                Rect {
                    width: first,
                    ..area
                },
                Rect {
                    x: area.x + first + 1,
                    width: second,
                    ..area
                },
            )
        }
        SplitDirection::Vertical => {
            let first = (area.height as f64 * ratio).round() as u16;
            let first = first.clamp(1, area.height.saturating_sub(2).max(1));
            let second = area.height.saturating_sub(first + 1);
            (
                Rect {
                    height: first,
                    ..area
                },
                Rect {
                    y: area.y + first + 1,
                    height: second,
                    ..area
                },
            )
        }
    }
}

/// Paints the one-cell divider between two panes.
fn draw_divider(
    app: &App,
    frame: &mut Frame,
    direction: SplitDirection,
    left: Rect,
    right: Rect,
    area: Rect,
) {
    let style = Style::default()
        .fg(app.theme.gutter)
        .bg(app.theme.background);
    match direction {
        SplitDirection::Horizontal => {
            let x = left.x + left.width;
            for y in area.y..area.y + area.height {
                if let Some(cell) = frame.buffer_mut().cell_mut(Position2::xy(x, y)) {
                    cell.set_char('│');
                    cell.set_style(style);
                }
            }
        }
        SplitDirection::Vertical => {
            let y = left.y + left.height;
            let _ = right;
            for x in area.x..area.x + area.width {
                if let Some(cell) = frame.buffer_mut().cell_mut(Position2::xy(x, y)) {
                    cell.set_char('─');
                    cell.set_style(style);
                }
            }
        }
    }
}

/// Draws one editor pane. `draw_content` reads the active editor throughout,
/// so we swap `active` for the duration of the call and restore it afterwards.
fn draw_editor_pane(app: &mut App, frame: &mut Frame, index: usize, area: Rect) {
    if index >= app.editors.len() {
        return;
    }
    let focused = index == app.active;
    app.editor_hits.push(EditorHit {
        area,
        editor: index,
        rows: Vec::new(),
    });
    let previous = app.active;
    app.active = index;
    draw_content(app, frame, area, focused);
    app.active = previous;
}

fn draw_content(app: &mut App, frame: &mut Frame, area: Rect, focused: bool) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let gw = gutter_width(app);
    let text_x = area.x + gw;
    let text_width = area.width.saturating_sub(gw) as usize;
    let rows = area.height as usize;

    // --- Scrolling: keep the cursor visible -----------------------------
    let (cursor_line, cursor_display) = {
        let ed = app.editor_mut();
        // A jump (goto line, search, restore) can leave the caret inside a
        // collapsed block; bring it back to the fold header before scrolling.
        if !ed.doc.has_selection() {
            ed.clamp_cursor_to_visible();
        }
        let pos = ed.doc.cursor_position();
        let cursor_line = pos.line;
        let cursor_display = {
            let text = ed.doc.buffer().line_str(cursor_line);
            display_col(&text, pos.col)
        };
        if !ed.free_scroll {
            if cursor_line < ed.scroll_line {
                ed.scroll_line = cursor_line;
            } else {
                // Folded lines do not consume a screen row, so measure in
                // visible lines rather than raw document lines.
                let visible = ed.visible_lines_between(ed.scroll_line, cursor_line + 1);
                if visible > rows {
                    ed.scroll_line = ed.scroll_top_for(cursor_line, rows);
                }
            }
            if ed.is_hidden(ed.scroll_line) {
                ed.scroll_line = ed.next_visible_line(ed.scroll_line);
            }
            if cursor_display < ed.scroll_col {
                ed.scroll_col = cursor_display;
            } else if text_width > 0 && cursor_display >= ed.scroll_col + text_width {
                ed.scroll_col = cursor_display + 1 - text_width;
            }
        }
        (cursor_line, cursor_display)
    };

    let top = app.editor().scroll_line;
    let scroll_col = app.editor().scroll_col;
    let sel = app.editor().doc.selection_range();
    let has_sel = app.editor().doc.has_selection();
    // Secondary selections: their ranges paint as selections, and a collapsed
    // caret is drawn as a reversed cell.
    let (extra_ranges, extra_carets) = {
        let doc = &app.editor().doc;
        let mut ranges = Vec::new();
        let mut carets = Vec::new();
        for s in doc.extra_selections() {
            let (start, end) = s.range();
            if start == end {
                let p = doc.position_of(start);
                carets.push((p.line, p.col));
            } else {
                ranges.push((start, end));
            }
        }
        (ranges, carets)
    };

    // Bracket matching: highlight the bracket under the caret and its partner.
    let bracket_marks: Vec<(usize, usize)> = bracket_pair(app)
        .map(|(a, b)| vec![a, b])
        .unwrap_or_default()
        .into_iter()
        .map(|index| {
            let p = app.editor().doc.position_of(index);
            (p.line, p.col)
        })
        .collect();
    // --- Render each visible line ---------------------------------------
    // Diagnostic overlays occupy a screen row of their own, so rows and
    // document lines are tracked separately (`app.editor_hits` records the
    // mapping for mouse clicks in each pane).
    let mut cursor_screen: Option<u16> = None;
    let mut screen_row = 0usize;
    let mut line_idx = app.editor().next_visible_line(top);
    while screen_row < rows {
        if line_idx >= app.editor().doc.buffer().len_lines() {
            break;
        }
        let y = area.y + screen_row as u16;
        if let Some(hit) = app.editor_hits.last_mut() {
            hit.rows.push((y, line_idx));
        }
        if line_idx == cursor_line {
            cursor_screen = Some(y);
        }
        let is_cursor_line = line_idx == cursor_line;
        let row_bg = if is_cursor_line {
            app.theme.cursor_line
        } else {
            app.theme.background
        };

        // Fill the row background across the full width.
        for x in area.x..area.x + area.width {
            if let Some(cell) = frame.buffer_mut().cell_mut(Position2::xy(x, y)) {
                cell.set_char(' ');
                cell.set_style(Style::default().bg(row_bg).fg(app.theme.foreground));
            }
        }

        // Gutter: diagnostic marker + line number, right-aligned.
        let diag = app.diagnostic_for_line(line_idx);
        let git_mark = app.editor().vcs_mark(line_idx);
        let (marker, marker_style) = if app.breakpoint_at(app.active, line_idx) {
            (
                "●".to_string(),
                Style::default().fg(app.theme.error).bg(row_bg),
            )
        } else {
            match &diag {
                Some(d) => {
                    let ch = match d.severity() {
                        Severity::Error => "E",
                        Severity::Warning => "W",
                        Severity::Information | Severity::Hint => "i",
                    };
                    (
                        ch.to_string(),
                        Style::default()
                            .fg(severity_color(app, d.severity()))
                            .bg(row_bg)
                            .add_modifier(Modifier::BOLD),
                    )
                }
                None => match git_mark {
                    Some(m) => {
                        let color = match m {
                            crate::vcs::VcsMark::Added => app.theme.status_accent,
                            crate::vcs::VcsMark::Modified => app.theme.warning,
                            crate::vcs::VcsMark::Deleted => app.theme.error,
                        };
                        (
                            m.as_char().to_string(),
                            Style::default().fg(color).bg(row_bg),
                        )
                    }
                    None => (" ".to_string(), Style::default().bg(row_bg)),
                },
            }
        };
        frame
            .buffer_mut()
            .set_string(area.x, y, &marker, marker_style);

        let num = format!("{:>width$}", line_idx + 1, width = (gw - 2) as usize);
        let num_style = if is_cursor_line {
            Style::default().fg(app.theme.gutter_active).bg(row_bg)
        } else {
            Style::default().fg(app.theme.gutter).bg(row_bg)
        };
        frame.buffer_mut().set_string(area.x + 1, y, num, num_style);

        // Fold indicator in the trailing gutter column: ▸ when collapsed,
        // ▾ when the block could be folded.
        let fold_glyph = if app.editor().is_fold_start(line_idx) {
            Some('▸')
        } else if app.editor().is_foldable(line_idx) {
            Some('▾')
        } else {
            None
        };
        if let Some(glyph) = fold_glyph {
            let mut buf = [0u8; 4];
            frame.buffer_mut().set_string(
                area.x + gw - 1,
                y,
                glyph.encode_utf8(&mut buf),
                Style::default().fg(app.theme.gutter).bg(row_bg),
            );
        }

        // Line text + highlights.
        let text = app.editor().doc.buffer().line_str(line_idx);
        let base = app.editor().doc.buffer().char_of_line(line_idx);
        let spans = app.editor_mut().highlights(line_idx);

        render_line_text(
            app,
            frame.buffer_mut(),
            text_x,
            y,
            &text,
            base,
            &spans,
            scroll_col,
            text_width,
            row_bg,
            sel,
            has_sel,
            &extra_ranges,
        );

        // Secondary carets on this line, drawn as reversed cells.
        if !extra_carets.is_empty() {
            let line_text = app.editor().doc.buffer().line_str(line_idx);
            for &(caret_line, caret_col) in &extra_carets {
                if caret_line != line_idx {
                    continue;
                }
                let display = display_col(&line_text, caret_col);
                if display < scroll_col {
                    continue;
                }
                let screen = display - scroll_col;
                if screen >= text_width {
                    continue;
                }
                let x = text_x + screen as u16;
                if let Some(cell) = frame.buffer_mut().cell_mut(Position2::xy(x, y)) {
                    let ch = cell.symbol().chars().next().unwrap_or(' ');
                    cell.set_char(if ch == '\0' { ' ' } else { ch });
                    cell.set_style(
                        Style::default()
                            .bg(app.theme.foreground)
                            .fg(app.theme.background),
                    );
                }
            }
        }

        // Bracket-match highlight for this line, if any.
        for &(bline, bcol) in &bracket_marks {
            if bline != line_idx {
                continue;
            }
            let line_text = app.editor().doc.buffer().line_str(line_idx);
            let display = display_col(&line_text, bcol);
            if display < scroll_col {
                continue;
            }
            let screen = display - scroll_col;
            if screen >= text_width {
                continue;
            }
            let x = text_x + screen as u16;
            if let Some(cell) = frame.buffer_mut().cell_mut(Position2::xy(x, y)) {
                cell.set_style(
                    Style::default()
                        .bg(app.theme.status_accent)
                        .fg(app.theme.background),
                );
            }
        }

        screen_row += 1;
        // Inline diagnostic: a floating message row directly under the line.
        if app.inline_diagnostics {
            if let Some(diag) = &diag {
                if screen_row < rows {
                    let y = area.y + screen_row as u16;
                    let bg = app.theme.status_bg;
                    for x in area.x..area.x + area.width {
                        if let Some(cell) = frame.buffer_mut().cell_mut(Position2::xy(x, y)) {
                            cell.set_char(' ');
                            cell.set_style(Style::default().bg(bg));
                        }
                    }
                    let color = severity_color(app, diag.severity());
                    frame.buffer_mut().set_string(
                        area.x,
                        y,
                        "↳",
                        Style::default()
                            .fg(color)
                            .bg(bg)
                            .add_modifier(Modifier::BOLD),
                    );
                    let message = diag.message.lines().next().unwrap_or("").trim();
                    let message = format!("{}: {message}", diag.severity().label());
                    let message = truncate_display(&message, text_width);
                    frame.buffer_mut().set_string(
                        text_x,
                        y,
                        &message,
                        Style::default().fg(color).bg(bg),
                    );
                    screen_row += 1;
                }
            }
        }
        line_idx = app.editor().next_visible_line(line_idx + 1);
    }
    if focused && !app.sidebar.focused() && app.diff.is_none() {
        if let Some(y) = cursor_screen {
            let cx = text_x as i64 + cursor_display as i64 - scroll_col as i64;
            if cx >= text_x as i64 {
                frame.set_cursor_position((cx as u16, y));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_line_text(
    app: &App,
    buf: &mut Buffer,
    text_x: u16,
    y: u16,
    text: &str,
    line_base: usize,
    spans: &[fast_text_syntax::HighlightSpan],
    scroll_col: usize,
    text_width: usize,
    row_bg: ratatui::style::Color,
    sel: (usize, usize),
    has_sel: bool,
    extra: &[(usize, usize)],
) {
    let theme = &app.theme;
    let chars: Vec<char> = text.chars().collect();
    let spell_miss: Vec<bool> = {
        let lang = app.editor().language;
        if app.spell_check
            && (lang == fast_text_syntax::LanguageId::Markdown
                || lang == fast_text_syntax::LanguageId::Plain)
        {
            let ranges = crate::spell::misspellings_in_line(text);
            if ranges.is_empty() {
                Vec::new()
            } else {
                let mut flags = vec![false; chars.len()];
                for (ci, (bi, _)) in text.char_indices().enumerate() {
                    if ranges.iter().any(|&(s, e)| bi >= s && bi < e) {
                        if let Some(f) = flags.get_mut(ci) {
                            *f = true;
                        }
                    }
                }
                flags
            }
        } else {
            Vec::new()
        }
    };
    let mut col = 0usize;

    for (i, &ch) in chars.iter().enumerate() {
        let char_index = line_base + i;

        // Highlight spans are relative to the start of this line.
        let kind = spans
            .iter()
            .find(|s| i >= s.start && i < s.end)
            .map(|s| s.kind)
            .unwrap_or(fast_text_syntax::TokenKind::Plain);

        let selected = (has_sel && char_index >= sel.0 && char_index < sel.1)
            || extra
                .iter()
                .any(|&(s, e)| char_index >= s && char_index < e);

        if ch == '\t' {
            let advance = TAB_WIDTH - (col % TAB_WIDTH);
            for k in 0..advance {
                let abs_col = col + k;
                if abs_col < scroll_col {
                    continue;
                }
                let screen = abs_col - scroll_col;
                if screen >= text_width {
                    return;
                }
                let sel_here = selected;
                let mut style = Style::default().bg(row_bg).patch(theme.token_style(kind));
                if sel_here {
                    style = style.bg(theme.selection);
                }
                if let Some(cell) = buf.cell_mut(Position2::xy(text_x + screen as u16, y)) {
                    cell.set_char(' ');
                    cell.set_style(style);
                }
            }
            col += advance;
            continue;
        }

        let width = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);

        if col + width <= scroll_col {
            col += width;
            continue;
        }
        let screen = col as i64 - scroll_col as i64;
        if screen + width as i64 > text_width as i64 {
            break;
        }
        if screen >= 0 {
            let mut style = Style::default().bg(row_bg).patch(theme.token_style(kind));
            if selected {
                style = style.bg(theme.selection);
            }
            if spell_miss.get(i).copied().unwrap_or(false) {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            if let Some(cell) = buf.cell_mut(Position2::xy(text_x + screen as u16, y)) {
                cell.set_char(ch);
                cell.set_style(style);
            }
            // Blank the continuation cells for wide glyphs.
            for k in 1..width {
                if let Some(cell) =
                    buf.cell_mut(Position2::xy(text_x + (screen as usize + k) as u16, y))
                {
                    cell.set_char(' ');
                    cell.set_style(style);
                }
            }
        }
        col += width;
    }
}

fn draw_status(app: &App, frame: &mut Frame, area: Rect) {
    let ed = app.editor();
    let dirty = if ed.doc.is_dirty() { " ●" } else { "" };
    let pos = ed.doc.cursor_position();
    let sel = if ed.doc.has_selection() {
        format!(" ({})", ed.doc.selection().len())
    } else {
        String::new()
    };

    let (added, modified, deleted) = app.vcs.counts();
    let counts = if added + modified + deleted > 0 {
        format!(" +{added} ~{modified} -{deleted}")
    } else {
        String::new()
    };
    let branch = app
        .vcs
        .head
        .as_deref()
        .map(|b| format!("  ⎇ {b}{counts}"))
        .unwrap_or_default();
    let left = format!(
        " {}{}  v{}{}",
        ed.title(),
        dirty,
        env!("CARGO_PKG_VERSION"),
        branch
    );
    let lang = format!("{} ", ed.language.name());
    let mode = app.vim.mode.label();
    let mode = if mode.is_empty() {
        String::new()
    } else {
        format!(" {mode} ")
    };
    let encoding = if ed.doc.buffer().is_read_only() {
        "RO"
    } else if app.lsp.active_languages().contains(&ed.language) {
        "LSP"
    } else {
        "UTF-8"
    };
    let (right, right_style) = match &app.message {
        Some(msg) => (
            format!(" {msg} "),
            Style::default()
                .bg(app.theme.status_bg)
                .fg(if app.is_error {
                    app.theme.error
                } else {
                    app.theme.warning
                }),
        ),
        // A script can own the right-hand side of the status line with
        // `set_status`. Transient messages still win so feedback is never
        // hidden behind a custom formatter.
        None if app.custom_status.is_none() => {
            let diags = app.diagnostics();
            let diag_part = app
                .diagnostics_summary(&diags)
                .map(|s| format!("  ·  {s}"))
                .unwrap_or_default();
            let line_part = app
                .diagnostic_for_line(pos.line)
                .map(|d| format!("  ·  {}", d.summary()))
                .unwrap_or_default();
            let focus = if app.focus_mode { "  ·  FOCUS" } else { "" };
            let spell = if app.spell_check { "  ·  SPELL" } else { "" };
            (
                format!(
                    "{diag_part}{line_part}{focus}{spell}  ·  Ln {}, Col {}{}  ·  {} ",
                    pos.line + 1,
                    pos.col + 1,
                    sel,
                    encoding
                ),
                Style::default()
                    .bg(app.theme.status_bg)
                    .fg(app.theme.status_fg),
            )
        }
        None => (
            format!(" {} ", app.custom_status.as_deref().unwrap_or("")),
            Style::default()
                .bg(app.theme.status_bg)
                .fg(app.theme.status_accent),
        ),
    };

    let width = area.width as usize;
    let used = left.chars().count()
        + 1
        + lang.chars().count()
        + mode.chars().count()
        + right.chars().count();
    let pad = width.saturating_sub(used);

    let line = Line::from(vec![
        Span::styled(
            left,
            Style::default()
                .bg(app.theme.status_bg)
                .fg(app.theme.status_fg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ", Style::default().bg(app.theme.status_bg)),
        Span::styled(
            lang,
            Style::default()
                .bg(app.theme.status_bg)
                .fg(app.theme.status_accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            mode,
            Style::default()
                .bg(app.theme.status_bg)
                .fg(app.theme.warning)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            " ".repeat(pad),
            Style::default()
                .bg(app.theme.status_bg)
                .fg(app.theme.status_fg),
        ),
        Span::styled(right, right_style),
    ]);

    frame.render_widget(Paragraph::new(line), area);
}

fn draw_prompt(app: &App, frame: &mut Frame, area: Rect) {
    let (label, input) = app.prompt.render().unwrap_or_default();
    let text = format!("{label}{input}");
    let style = Style::default()
        .bg(app.theme.prompt_bg)
        .fg(if app.is_error {
            app.theme.error
        } else {
            app.theme.foreground
        });
    frame.render_widget(Paragraph::new(Line::from(Span::styled(text, style))), area);
    // Place the terminal cursor at the end of the input.
    let x = (label.chars().count() + input.chars().count()) as u16;
    if x < area.width {
        frame.set_cursor_position((area.x + x, area.y));
    }
}

fn draw_help(app: &App, frame: &mut Frame, area: Rect) {
    let lines = vec![
        Line::from(Span::styled(
            " Fast Text — Help ",
            Style::default()
                .fg(app.theme.status_accent)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(" Ctrl+S  Save          F2      Save as"),
        Line::from(" Ctrl+O  Open file      Ctrl+N  New buffer"),
        Line::from(" Ctrl+W  Close buffer   Ctrl+Q  Quit"),
        Line::from(" Ctrl+Z  Undo          Ctrl+Y  Redo"),
        Line::from(" Ctrl+Shift+F  Find    F3/Shift+F3  Find next/prev"),
        Line::from(" Ctrl+F  Files         Ctrl+P  Command palette"),
        Line::from(" Ctrl+H  Replace       Ctrl+G  Go to line"),
        Line::from(" Ctrl+L  Language      Ctrl+A  Select all"),
        Line::from(" Ctrl+X/C/V  Cut/Copy/Paste"),
        Line::from(" Ctrl+P  Fuzzy file finder"),
        Line::from(" Ctrl+Shift+C  Command palette"),
        Line::from(" Ctrl+E  Eval TextWrite"),
        Line::from(" Ctrl+Space  Complete   Alt+K  Hover   F12  Definition"),
        Line::from(" Shift+F12  References  Ctrl+F12  Implementation  Alt+Shift+O  Symbols"),
        Line::from(" Ctrl+Shift+M  Problems   Ctrl+P  Command palette"),
        Line::from(" Ctrl+T  Toggle theme  Esc     Clear selection"),
        Line::from(" Ctrl+B  Explorer      Shift+Ctrl+O  Folder"),
        Line::from(" Ctrl+M / Alt+M  Manage plugins"),
        Line::from(" Ctrl+Tab  Next tab    Ctrl+W  Close tab"),
        Line::from(" ft -O a b  Open as split panes"),
        Line::from(" Ctrl+←/↑ Prev pane  Ctrl+→/↓ Next pane"),
        Line::from(" Alt+1/2/3  Cursor bar/block/underline"),
        Line::from(" Alt+R  Run automation  Alt+H  Help"),
        Line::from(" Alt+C  Terminal (PTY)  ·  Alt+U  Check for updates"),
        Line::from(" Alt+V  Vim layer  ·  Alt+: / :  Command bar (:w :q :theme…)"),
        Line::from(" Shift+Arrows  Select  Alt+←/→  Word move"),
        Line::from(" Alt+↑/↓  Move line   Alt+Shift+↑/↓  Add cursors"),
        Line::from(" Alt+Z  Fold   Alt+Shift+Z  Fold all   Alt+Shift+X  Unfold all"),
        Line::from(" F5  Debug/Continue   F9  Breakpoint   F10/F11  Step over/into"),
        Line::from(" Shift+F11  Step out   Shift+F5  Stop   Ctrl+F5  Run file"),
        Line::from(" Palette: Git: Diff file — Tab unified/side-by-side, [ ] resize"),
        Line::from(" Ctrl+D  Select next occurrence"),
        Line::from(" Ctrl+/  Comment   Shift+Ctrl+D  Duplicate line"),
        Line::from(" Shift+Ctrl+K  Delete line  Alt+O  Symbols"),
        Line::from(" Shift+Ctrl+F / Alt+F  Find in files"),
        Line::from(" Alt+N  Rename   Shift+Ctrl+I  Format   Ctrl+.  Code actions"),
        Line::from(" F6  Record macro  F7  Replay macro"),
        Line::from(" Sidebar: ↑↓ ←→ Enter   n file  N folder  r reload  . hidden"),
        Line::from(" Mouse: click a file or tab; ✕ closes a tab"),
        Line::from(" Config: $XDG_CONFIG_HOME/fast-text/config.toml — rebind keys here"),
        Line::from(""),
        Line::from(Span::styled(
            " Press any key to close ",
            Style::default().fg(app.theme.gutter),
        )),
    ];

    let popup = centered_rect(72, 80, area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.tab_active))
        .style(Style::default().bg(app.theme.status_bg));
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .alignment(Alignment::Left)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .style(
                Style::default()
                    .bg(app.theme.status_bg)
                    .fg(app.theme.foreground),
            ),
        popup,
    );
}

/// The self-update modal: offers a new release, shows install progress,
/// offers a restart, or reports a failure.
fn draw_update_dialog(app: &mut App, frame: &mut Frame, area: Rect) {
    use crate::app::{UpdateButton, UpdateState};

    let version = env!("CARGO_PKG_VERSION");
    let mut progress_fraction: Option<Option<f32>> = None;
    let (title, body, buttons): (
        String,
        Vec<Line<'static>>,
        Vec<(&'static str, UpdateButton)>,
    ) = match app.update.clone() {
        UpdateState::Checking => (
            " Update check ".to_string(),
            vec![
                Line::from(format!(" Checking for a newer Fast Text (v{version})…")),
                Line::from(""),
                Line::from(" Press Esc to keep working; the result appears here."),
            ],
            vec![],
        ),
        UpdateState::Available { tag } => (
            " Update available ".to_string(),
            vec![
                Line::from(format!(" Fast Text {tag} has been released.")),
                Line::from(format!(" You are running v{version}.")),
                Line::from(""),
                Line::from(" Download and install it now?"),
            ],
            vec![
                ("Yes, update", UpdateButton::Yes),
                ("Not now", UpdateButton::No),
            ],
        ),
        UpdateState::Installing {
            tag,
            message,
            fraction,
        } => {
            progress_fraction = Some(fraction);
            (
                format!(" Installing {tag} "),
                vec![
                    Line::from(format!(" {message}")),
                    Line::from(""),
                    Line::from(" Keep this window open until it finishes."),
                ],
                vec![],
            )
        }
        UpdateState::ReadyToRestart { tag } => (
            " Update installed ".to_string(),
            vec![
                Line::from(format!(" Fast Text {tag} is installed.")),
                Line::from(""),
                Line::from(" Restart now to start using it."),
            ],
            vec![
                ("Restart now", UpdateButton::Restart),
                ("Later", UpdateButton::Later),
            ],
        ),
        UpdateState::Failed { tag, error } => {
            let headline = match &tag {
                Some(tag) => format!(" Fast Text {tag} could not be installed."),
                None => " The update check did not work.".to_string(),
            };
            (
                " Update failed ".to_string(),
                vec![
                    Line::from(headline),
                    Line::from(""),
                    Line::from(format!(" {error}")),
                ],
                vec![("Close", UpdateButton::Close)],
            )
        }
        UpdateState::Idle => return,
    };

    let popup = centered_rect(64, 32, area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.status_accent))
        .style(Style::default().bg(app.theme.status_bg))
        .title(Span::styled(
            title,
            Style::default()
                .fg(app.theme.status_accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    if let Some(fraction) = progress_fraction {
        let body_rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(rows[0]);
        frame.render_widget(
            Paragraph::new(body).style(
                Style::default()
                    .bg(app.theme.status_bg)
                    .fg(app.theme.foreground),
            ),
            body_rows[0],
        );
        if body_rows[1].height > 0 && body_rows[1].width > 0 {
            let ratio = fraction.unwrap_or(0.0).clamp(0.0, 1.0) as f64;
            let label = if let Some(f) = fraction {
                format!("{}%", (f * 100.0).round() as u16)
            } else {
                "Working…".to_string()
            };
            let gauge = Gauge::default()
                .gauge_style(
                    Style::default()
                        .fg(app.theme.status_accent)
                        .bg(app.theme.background),
                )
                .ratio(ratio)
                .label(Span::styled(
                    label,
                    Style::default()
                        .fg(app.theme.foreground)
                        .add_modifier(Modifier::BOLD),
                ));
            frame.render_widget(gauge, body_rows[1]);
        }
    } else {
        frame.render_widget(
            Paragraph::new(body).style(
                Style::default()
                    .bg(app.theme.status_bg)
                    .fg(app.theme.foreground),
            ),
            rows[0],
        );
    }

    // The button row is redrawn every frame; clicks hit-test against it.
    app.update_hits.clear();
    let row = rows[1];
    let mut x = row.x;
    for (label, button) in buttons {
        let text = format!("[ {label} ]");
        let width = UnicodeWidthStr::width(text.as_str()) as u16;
        if width == 0 || x + width > row.x + row.width {
            break;
        }
        let rect = Rect {
            x,
            y: row.y,
            width,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                text,
                Style::default()
                    .bg(app.theme.status_bg)
                    .fg(app.theme.status_accent)
                    .add_modifier(Modifier::BOLD),
            ))),
            rect,
        );
        app.update_hits.push((rect, button));
        x += width + 1;
    }
}

/// The consent dialog for a missing language server.
fn draw_lsp_install_dialog(app: &mut App, frame: &mut Frame, area: Rect) {
    use crate::app::LspInstallState;

    let (title, body): (&str, Vec<Line<'static>>) = match &app.lsp_install {
        LspInstallState::Idle => return,
        LspInstallState::Offer { hint } => (
            " Language server ",
            vec![
                Line::from(vec![
                    Span::styled(
                        format!(" {}", hint.language.name()),
                        Style::default()
                            .fg(app.theme.status_accent)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" · ", Style::default().fg(app.theme.gutter)),
                    Span::styled(
                        hint.program.clone(),
                        Style::default().fg(app.theme.foreground),
                    ),
                ]),
                Line::from(""),
                Line::from(" Completion, hover and diagnostics need a language server."),
                Line::from(" None is installed for this language yet."),
                Line::from(""),
                Line::from(vec![
                    Span::styled(" Install: ", Style::default().fg(app.theme.gutter)),
                    Span::styled(
                        hint.command_line(),
                        Style::default()
                            .fg(app.theme.status_accent)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(vec![
                    Span::styled(" Docs:    ", Style::default().fg(app.theme.gutter)),
                    Span::styled(hint.docs, Style::default().fg(app.theme.status_accent)),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        " [y] Install ",
                        Style::default()
                            .fg(app.theme.status_accent)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" [n] Skip", Style::default().fg(app.theme.gutter)),
                ]),
            ],
        ),
        LspInstallState::Installing { program, .. } => (
            " Installing language server ",
            vec![
                Line::from(format!(" Installing {program}…")),
                Line::from(""),
                Line::from(" This runs in the background; Fast Text stays usable."),
                Line::from(" The server starts on its own when the install finishes."),
            ],
        ),
        LspInstallState::Failed { error, .. } => (
            " Install failed ",
            vec![
                Line::from(" The language server could not be installed."),
                Line::from(""),
                Line::from(format!(" {error}")),
                Line::from(""),
                Line::from(" Press any key to close, or run 'Retry language server'"),
                Line::from(" from the command palette to try again."),
            ],
        ),
    };

    let popup = centered_rect(72, 42, area);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.status_accent))
        .style(Style::default().bg(app.theme.status_bg))
        .title(Span::styled(
            title,
            Style::default()
                .fg(app.theme.status_accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    frame.render_widget(
        Paragraph::new(body)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .style(
                Style::default()
                    .bg(app.theme.status_bg)
                    .fg(app.theme.foreground),
            ),
        inner,
    );
}

/// The centred list overlay: symbols, code actions, find-in-files results.
fn draw_picker(app: &mut App, frame: &mut Frame, area: Rect) {
    let popup = centered_rect(80, 70, area);
    frame.render_widget(Clear, popup);

    let title = app.picker.title().to_string();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.tab_active))
        .style(Style::default().bg(app.theme.status_bg))
        .title(Span::styled(
            format!(" {title} "),
            Style::default()
                .fg(app.theme.status_accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);
    let list_area = rows[0];
    let footer_area = rows[1];

    app.picker.set_view_height(list_area.height as usize);
    app.picker.set_area(popup, list_area);

    let height = list_area.height as usize;
    let start = app.picker.scroll();
    let selected = app.picker.selected();
    let items = app.picker.items();
    let mut lines: Vec<Line> = Vec::new();
    for (index, item) in items.iter().enumerate().skip(start).take(height) {
        let badge = if item.badge.is_empty() {
            String::new()
        } else {
            format!("{} ", item.badge)
        };
        let mut spans = vec![Span::styled(
            format!(" {badge}{}", item.label),
            Style::default().fg(app.theme.foreground),
        )];
        if !item.detail.is_empty() {
            spans.push(Span::styled(
                format!("  {}", item.detail),
                Style::default().fg(app.theme.gutter),
            ));
        }
        let style = if index == selected {
            Style::default()
                .bg(app.theme.selection)
                .fg(app.theme.foreground)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(spans).style(style));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            " No matches ",
            Style::default().fg(app.theme.gutter),
        )));
    }
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(app.theme.status_bg)),
        list_area,
    );

    let footer = if app.picker.footer().is_empty() {
        " Enter opens · Esc closes ".to_string()
    } else {
        format!(" {} · Enter opens · Esc closes ", app.picker.footer())
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            footer,
            Style::default()
                .fg(app.theme.gutter)
                .bg(app.theme.status_bg),
        ))),
        footer_area,
    );
}

/// The in-editor git diff popup (unified or side-by-side).
fn draw_diff(app: &mut App, frame: &mut Frame, area: Rect) {
    use crate::diff::DiffMode;

    let Some(view) = app.diff.as_ref() else {
        return;
    };
    let popup = centered_rect(94, 88, area);
    let bg = app.theme.status_bg;
    let fg = app.theme.foreground;
    let added_color = app.theme.status_accent;
    let removed_color = app.theme.error;
    let gutter = app.theme.gutter;

    let summary = format!(
        " {} — {} added, {} removed ",
        view.title, view.added, view.removed
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.tab_active))
        .style(Style::default().bg(bg))
        .title(Span::styled(
            summary,
            Style::default()
                .fg(app.theme.status_accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height < 3 {
        return;
    }

    let header = Rect::new(inner.x, inner.y, inner.width, 1);
    let body = Rect::new(
        inner.x,
        inner.y + 1,
        inner.width,
        inner.height.saturating_sub(2),
    );
    let footer = Rect::new(
        inner.x,
        inner.y + inner.height.saturating_sub(1),
        inner.width,
        1,
    );

    let mut header_spans = vec![Span::styled(
        format!(" {}", view.path.display()),
        Style::default().fg(gutter).bg(bg),
    )];
    if let Some(note) = &view.note {
        header_spans.push(Span::styled(
            format!("  ({note})"),
            Style::default().fg(removed_color).bg(bg),
        ));
    }
    header_spans.push(Span::styled(
        format!("  ·  {}", view.mode.label()),
        Style::default().fg(fg).bg(bg),
    ));
    frame.render_widget(
        Paragraph::new(Line::from(header_spans)).style(Style::default().bg(bg)),
        header,
    );

    let rows = &view.rows;
    let scroll = view.scroll.min(rows.len());
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " No changes ",
                Style::default().fg(gutter).bg(bg),
            ))),
            body,
        );
    } else {
        match view.mode {
            DiffMode::Unified => {
                draw_diff_unified(
                    frame,
                    body,
                    rows,
                    scroll,
                    bg,
                    fg,
                    added_color,
                    removed_color,
                    gutter,
                );
            }
            DiffMode::SideBySide => {
                draw_diff_split(
                    frame,
                    body,
                    rows,
                    scroll,
                    view.ratio,
                    bg,
                    fg,
                    added_color,
                    removed_color,
                    gutter,
                );
            }
        }
    }

    let hints = match view.mode {
        DiffMode::Unified => " Tab side-by-side · j/k scroll · q close ",
        DiffMode::SideBySide => " Tab unified · [ ] resize · j/k scroll · q close ",
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hints,
            Style::default().fg(gutter).bg(bg),
        )))
        .style(Style::default().bg(bg)),
        footer,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_diff_unified(
    frame: &mut Frame,
    body: Rect,
    rows: &[crate::diff::DiffRow],
    scroll: usize,
    bg: Color,
    fg: Color,
    added_color: Color,
    removed_color: Color,
    gutter: Color,
) {
    use crate::diff::LineTag;
    let mut y = body.y;
    let bottom = body.y + body.height;
    let number_width = rows
        .iter()
        .filter_map(|r| r.right.as_ref().map(|(n, _)| *n))
        .max()
        .unwrap_or(1)
        .to_string()
        .len()
        .max(3);

    let emit =
        |frame: &mut Frame, y: &mut u16, sign: char, number: usize, text: &str, color: Color| {
            if *y >= bottom {
                return;
            }
            let prefix = format!("{sign} {number:>number_width$} ");
            let text = fit_text(
                text,
                body.width.saturating_sub(prefix.len() as u16) as usize,
            );
            frame
                .buffer_mut()
                .set_string(body.x, *y, &prefix, Style::default().fg(gutter).bg(bg));
            frame.buffer_mut().set_string(
                body.x + prefix.len() as u16,
                *y,
                &text,
                Style::default().fg(color).bg(bg),
            );
            *y += 1;
        };

    for row in rows.iter().skip(scroll) {
        if y >= bottom {
            break;
        }
        match row.tag {
            LineTag::Context => {
                if let Some((number, text)) = &row.left {
                    emit(frame, &mut y, ' ', *number, text, fg);
                }
            }
            LineTag::Removed => {
                if let Some((number, text)) = &row.left {
                    emit(frame, &mut y, '-', *number, text, removed_color);
                }
            }
            LineTag::Added => {
                if let Some((number, text)) = &row.right {
                    emit(frame, &mut y, '+', *number, text, added_color);
                }
            }
            LineTag::Modified => {
                if let Some((number, text)) = &row.left {
                    emit(frame, &mut y, '-', *number, text, removed_color);
                }
                if let Some((number, text)) = &row.right {
                    emit(frame, &mut y, '+', *number, text, added_color);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_diff_split(
    frame: &mut Frame,
    body: Rect,
    rows: &[crate::diff::DiffRow],
    scroll: usize,
    ratio: f64,
    bg: Color,
    fg: Color,
    added_color: Color,
    removed_color: Color,
    gutter: Color,
) {
    use crate::diff::LineTag;
    let min_side = 10u16;
    let left_w = ((body.width as f64 * ratio).round() as u16).clamp(
        min_side,
        body.width.saturating_sub(min_side + 1).max(min_side),
    );
    let divider_x = body.x + left_w;
    let right_x = divider_x + 1;
    let right_w = body.width.saturating_sub(left_w + 1);
    let number_width = 4usize;

    let bottom = body.y + body.height;
    for (i, row) in rows.iter().skip(scroll).enumerate() {
        let y = body.y + i as u16;
        if y >= bottom {
            break;
        }
        let left = row.left.as_ref();
        let right = row.right.as_ref();
        let left_color = match row.tag {
            LineTag::Added => fg,
            _ => {
                if left.is_some() {
                    if right.is_some() {
                        if left.map(|(_, t)| t.as_str()) == right.map(|(_, t)| t.as_str()) {
                            fg
                        } else {
                            removed_color
                        }
                    } else {
                        removed_color
                    }
                } else {
                    fg
                }
            }
        };
        let right_color = match row.tag {
            LineTag::Removed => fg,
            LineTag::Added => added_color,
            LineTag::Modified => added_color,
            LineTag::Context => fg,
        };
        draw_diff_side(
            frame,
            body.x,
            y,
            left_w,
            left,
            left_color,
            bg,
            gutter,
            number_width,
        );
        draw_diff_side(
            frame,
            right_x,
            y,
            right_w,
            right,
            if right.is_some() { right_color } else { fg },
            bg,
            gutter,
            number_width,
        );
        if let Some(cell) = frame.buffer_mut().cell_mut(Position::new(divider_x, y)) {
            cell.set_char('│');
            cell.set_style(Style::default().fg(gutter).bg(bg));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_diff_side(
    frame: &mut Frame,
    x: u16,
    y: u16,
    width: u16,
    line: Option<&(usize, String)>,
    color: Color,
    bg: Color,
    gutter: Color,
    number_width: usize,
) {
    let prefix = match line {
        Some((number, _)) => format!(" {:>number_width$} ", number),
        None => " ".repeat(number_width + 2),
    };
    frame
        .buffer_mut()
        .set_string(x, y, &prefix, Style::default().fg(gutter).bg(bg));
    if let Some((_, text)) = line {
        let text = fit_text(text, width.saturating_sub(prefix.len() as u16) as usize);
        frame.buffer_mut().set_string(
            x + prefix.len() as u16,
            y,
            &text,
            Style::default().fg(color).bg(bg),
        );
    }
}

/// Expands tabs and clips `text` to `width` terminal cells.
fn fit_text(text: &str, width: usize) -> String {
    let expanded = text.replace('\t', "    ");
    let mut out = String::new();
    let mut used = 0usize;
    for ch in expanded.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if used + w > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out
}

/// The Visual-Studio-style plugin manager overlay.
fn draw_plugin_manager(app: &mut App, frame: &mut Frame, area: Rect) {
    let popup = centered_rect(92, 84, area);
    frame.render_widget(Clear, popup);

    let total = app.plugin_manager.installed().len();
    let enabled = app.plugin_manager.enabled_count();
    let available = app.plugin_manager.available().len();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(app.theme.tab_active))
        .style(Style::default().bg(app.theme.status_bg))
        .title(Span::styled(
            format!(" Manage Plugins — {enabled}/{total} enabled · {available} to install "),
            Style::default()
                .fg(app.theme.status_accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height < 4 {
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);
    let tabs = rows[0];
    let body = rows[1];
    let footer = rows[2];

    draw_plugin_tabs(app, frame, tabs);

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
        .split(body);
    let list_area = cols[0];
    let detail_area = cols[1];

    app.plugin_manager
        .set_view_height(list_area.height as usize);
    app.plugin_manager.set_area(inner, list_area);

    draw_plugin_list(app, frame, list_area);
    draw_plugin_details(app, frame, detail_area);

    let hint_style = Style::default()
        .fg(app.theme.gutter)
        .bg(app.theme.status_bg);
    let (hint, hint_style) = match app.plugin_manager.pending_delete_name() {
        Some(name) => (
            format!(" Delete {name}?  y = yes, any other key = cancel "),
            Style::default().fg(app.theme.error).bg(app.theme.status_bg),
        ),
        None => match app.plugin_manager.tab() {
            ManagerTab::Installed => (
                " Tab: catalog · Space/Enter toggles · i installs from a path · d deletes · r rescans · Esc closes "
                    .to_string(),
                hint_style,
            ),
            ManagerTab::Available => (
                " Tab: installed · Space/Enter installs the highlighted plugin · r rescans · Esc closes "
                    .to_string(),
                hint_style,
            ),
        },
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(hint, hint_style))),
        footer,
    );
}

/// The Installed / Available tab strip at the top of the manager.
fn draw_plugin_tabs(app: &App, frame: &mut Frame, area: Rect) {
    let manager = &app.plugin_manager;
    let active = manager.tab();
    let mut spans: Vec<Span> = Vec::new();
    for tab in [ManagerTab::Installed, ManagerTab::Available] {
        let count = match tab {
            ManagerTab::Installed => manager.installed().len(),
            ManagerTab::Available => manager.available().len(),
        };
        let style = if tab == active {
            Style::default()
                .bg(app.theme.selection)
                .fg(app.theme.foreground)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(app.theme.gutter)
        };
        spans.push(Span::styled(format!(" {} ({count}) ", tab.title()), style));
        spans.push(Span::raw(" "));
    }
    let paragraph =
        Paragraph::new(Line::from(spans)).style(Style::default().bg(app.theme.status_bg));
    frame.render_widget(paragraph, area);
}

/// The left-hand list of plugins in the manager overlay.
fn draw_plugin_list(app: &App, frame: &mut Frame, area: Rect) {
    let manager = &app.plugin_manager;
    let height = area.height as usize;
    let scroll = manager.list_scroll();
    let selected = manager.list_selected();
    let mut lines: Vec<Line> = Vec::new();

    match manager.tab() {
        ManagerTab::Installed => {
            let entries = manager.installed();
            let end = (scroll + height).min(entries.len());
            for (index, entry) in entries.iter().enumerate().take(end).skip(scroll) {
                let check = if entry.enabled { "[x]" } else { "[ ]" };
                let mark = if entry.error.is_some() { '!' } else { ' ' };
                let text = format!(" {check}{mark} {}  ({})", entry.name, entry.kind.badge());
                let style = if index == selected {
                    Style::default()
                        .bg(app.theme.selection)
                        .fg(app.theme.foreground)
                        .add_modifier(Modifier::BOLD)
                } else if entry.enabled {
                    Style::default().fg(app.theme.foreground)
                } else {
                    Style::default().fg(app.theme.gutter)
                };
                lines.push(Line::from(Span::styled(text, style)));
            }
            if lines.is_empty() {
                lines.push(Line::from(Span::styled(
                    " No plugins installed — press Tab for the catalog ",
                    Style::default().fg(app.theme.gutter),
                )));
            }
        }
        ManagerTab::Available => {
            let available = manager.available();
            let end = (scroll + height).min(available.len());
            for (index, plugin) in available.iter().enumerate().take(end).skip(scroll) {
                let text = format!(" [+] {}  ({})", plugin.title, plugin.file_name);
                let style = if index == selected {
                    Style::default()
                        .bg(app.theme.selection)
                        .fg(app.theme.foreground)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(app.theme.foreground)
                };
                lines.push(Line::from(Span::styled(text, style)));
            }
            if lines.is_empty() {
                lines.push(Line::from(Span::styled(
                    " Everything in the catalog is installed ",
                    Style::default().fg(app.theme.gutter),
                )));
            }
        }
    }
    let paragraph = Paragraph::new(lines).style(Style::default().bg(app.theme.status_bg));
    frame.render_widget(paragraph, area);
}

/// The right-hand details pane of the plugin manager.
fn draw_plugin_details(app: &App, frame: &mut Frame, area: Rect) {
    let theme = &app.theme;
    let manager = &app.plugin_manager;
    let mut lines: Vec<Line> = Vec::new();

    match manager.tab() {
        ManagerTab::Available => {
            if let Some(plugin) = manager.selected_catalog() {
                lines.push(Line::from(Span::styled(
                    plugin.title.to_string(),
                    Style::default()
                        .fg(theme.status_accent)
                        .add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(vec![
                    Span::styled("TextWrite", Style::default().fg(theme.tab_active)),
                    Span::raw("  "),
                    Span::styled("not installed", Style::default().fg(theme.warning)),
                ]));
                lines.push(Line::from(Span::styled(
                    plugin.file_name.to_string(),
                    Style::default().fg(theme.gutter),
                )));
                lines.push(Line::from(""));
                lines.push(Line::from(plugin.description.to_string()));
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "Press Enter (or i) to install this plugin.",
                    Style::default().fg(theme.status_accent),
                )));
                if let Some(error) = manager.install_error() {
                    lines.push(Line::from(""));
                    lines.push(Line::from(Span::styled(
                        format!("error: {error}"),
                        Style::default().fg(theme.error),
                    )));
                }
            } else {
                lines.push(Line::from(Span::styled(
                    " Everything in the catalog is installed ",
                    Style::default().fg(theme.gutter),
                )));
            }
        }
        ManagerTab::Installed => {
            if let Some(entry) = manager.selected_entry() {
                lines.push(Line::from(Span::styled(
                    entry.name.clone(),
                    Style::default()
                        .fg(theme.status_accent)
                        .add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(vec![
                    Span::styled(entry.kind.label(), Style::default().fg(theme.tab_active)),
                    Span::raw("  "),
                    Span::styled(
                        if entry.enabled { "enabled" } else { "disabled" },
                        Style::default().fg(if entry.enabled {
                            theme.foreground
                        } else {
                            theme.gutter
                        }),
                    ),
                ]));
                lines.push(Line::from(Span::styled(
                    entry.path.display().to_string(),
                    Style::default().fg(theme.gutter),
                )));
                let all = entry.permissions == Capabilities::all();
                lines.push(Line::from(vec![
                    Span::styled("permissions  ", Style::default().fg(theme.gutter)),
                    Span::styled(
                        entry.permissions.names(),
                        Style::default().fg(if all { theme.foreground } else { theme.warning }),
                    ),
                ]));
                if !entry.description.is_empty() {
                    lines.push(Line::from(""));
                    lines.push(Line::from(entry.description.clone()));
                }
                lines.push(Line::from(""));
                if let Some(error) = &entry.error {
                    lines.push(Line::from(Span::styled(
                        format!("error: {error}"),
                        Style::default().fg(theme.error),
                    )));
                    lines.push(Line::from(""));
                }
                lines.push(Line::from(Span::styled(
                    format!("Commands ({})", entry.commands.len()),
                    Style::default().fg(theme.status_accent),
                )));
                for command in &entry.commands {
                    let mut spans = vec![Span::raw(format!("  {}", command.title))];
                    if let Some((key, _)) = entry
                        .keybindings
                        .iter()
                        .find(|(_, title)| title == &command.title)
                    {
                        spans.push(Span::styled(
                            format!("   {}", key.display()),
                            Style::default().fg(theme.status_accent),
                        ));
                    }
                    lines.push(Line::from(spans));
                }
                // Bindings that point at commands the plugin never registered.
                let orphans: Vec<&(KeySpec, String)> = entry
                    .keybindings
                    .iter()
                    .filter(|(_, title)| !entry.commands.iter().any(|c| &c.title == title))
                    .collect();
                if !orphans.is_empty() {
                    lines.push(Line::from(""));
                    lines.push(Line::from(Span::styled(
                        format!("Keybindings ({})", entry.keybindings.len()),
                        Style::default().fg(theme.status_accent),
                    )));
                    for (key, title) in orphans {
                        lines.push(Line::from(format!("  {}  {title}", key.display())));
                    }
                }
            } else {
                lines.push(Line::from(Span::styled(
                    " No plugins installed ",
                    Style::default().fg(theme.gutter),
                )));
            }
        }
    }

    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme.status_bg)),
        area,
    );
}

/// The floating debugger panel on the right edge of the screen.
fn draw_debug_panel(app: &mut App, frame: &mut Frame, area: Rect) {
    let Some(session) = app.debug.as_ref() else {
        return;
    };
    let width = 58.min(area.width.saturating_sub(2));
    if width < 24 || area.height < 8 {
        return;
    }
    let rect = Rect::new(
        area.x + area.width - width,
        area.y + 1,
        width,
        area.height.saturating_sub(2),
    );
    frame.render_widget(Clear, rect);

    let focused = app.debug_ui.focus;
    let border = if focused {
        app.theme.status_accent
    } else {
        app.theme.gutter
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border))
        .style(Style::default().bg(app.theme.status_bg))
        .title(Span::styled(
            format!(
                " Debug · {} · {} ",
                session.adapter_name,
                session.phase.label()
            ),
            Style::default()
                .fg(app.theme.status_accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.width == 0 || inner.height < 2 {
        return;
    }

    let (lines, selected_line) = debug_lines(app);
    let height = inner.height as usize;
    let scroll = &mut app.debug_ui.scroll;
    if selected_line < *scroll as usize {
        *scroll = selected_line as u16;
    } else if selected_line >= *scroll as usize + height {
        *scroll = (selected_line + 1 - height) as u16;
    }
    let max_scroll = lines.len().saturating_sub(height) as u16;
    if *scroll > max_scroll {
        *scroll = max_scroll;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);
    frame.render_widget(
        Paragraph::new(lines)
            .scroll((*scroll, 0))
            .style(Style::default().bg(app.theme.status_bg)),
        rows[0],
    );
    let hint = if app.debug_ui.section == Section::Watches {
        " Tab section · Enter eval · w watch · x remove · F5/F10/F11 step · q close "
    } else {
        " Tab section · Enter open · w watch · F5/F10/F11 step · q close "
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hint,
            Style::default()
                .fg(app.theme.gutter)
                .bg(app.theme.status_bg),
        ))),
        rows[1],
    );
}

/// Rows of the debug panel, plus the index of the selected row.
fn debug_lines(app: &App) -> (Vec<Line<'static>>, usize) {
    let Some(session) = app.debug.as_ref() else {
        return (Vec::new(), 0);
    };
    let ui = &app.debug_ui;
    let theme = &app.theme;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut selected_line = 0usize;

    let header = |lines: &mut Vec<Line<'static>>, section: Section, count: usize| {
        let active = ui.section == section;
        let style = if active {
            Style::default()
                .fg(theme.status_accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.gutter)
        };
        lines.push(Line::from(Span::styled(
            format!(" {} ({count})", section.title()),
            style,
        )));
    };
    let row = |lines: &mut Vec<Line<'static>>, selected: bool, text: String, color: Color| {
        let style = if selected {
            Style::default()
                .bg(theme.selection)
                .fg(theme.foreground)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(color)
        };
        lines.push(Line::from(Span::styled(text, style)));
    };

    // Threads.
    let section = Section::Threads;
    header(&mut lines, section, session.threads.len());
    if session.threads.is_empty() {
        row(&mut lines, false, "   (none)".to_string(), theme.gutter);
    }
    for (i, thread) in session.threads.iter().enumerate() {
        let selected = ui.section == section && ui.selected(section) == i;
        if selected {
            selected_line = lines.len();
        }
        let marker = if Some(thread.id) == session.thread_id {
            "▶"
        } else {
            " "
        };
        row(
            &mut lines,
            selected,
            format!("  {marker} {}", thread.name),
            theme.foreground,
        );
    }

    // Call stack.
    let section = Section::Stack;
    header(&mut lines, section, session.frames.len());
    if session.frames.is_empty() {
        row(&mut lines, false, "   (none)".to_string(), theme.gutter);
    }
    for (i, frame) in session.frames.iter().enumerate() {
        let selected = ui.section == section && ui.selected(section) == i;
        if selected {
            selected_line = lines.len();
        }
        let marker = if i == session.frame_index { "▶" } else { " " };
        let location = frame.location().unwrap_or_default();
        row(
            &mut lines,
            selected,
            format!("  {marker} {}  {}", frame.name, location),
            theme.foreground,
        );
    }

    // Variables tree.
    let section = Section::Variables;
    header(&mut lines, section, session.variables.len());
    if session.variables.is_empty() {
        row(&mut lines, false, "   (none)".to_string(), theme.gutter);
    }
    let mut last_scope: Option<usize> = None;
    for (i, node) in session.variables.iter().enumerate() {
        if node.depth == 0 && last_scope != Some(node.scope) {
            last_scope = Some(node.scope);
            let name = session
                .scopes
                .get(node.scope)
                .map(|s| s.name.as_str())
                .unwrap_or("Variables");
            lines.push(Line::from(Span::styled(
                format!("   [{name}]"),
                Style::default().fg(theme.tab_active),
            )));
        }
        let selected = ui.section == section && ui.selected(section) == i;
        if selected {
            selected_line = lines.len();
        }
        let marker = if node.expanded {
            "▾"
        } else if node.variable.variables_reference > 0 {
            "▸"
        } else {
            " "
        };
        let indent = "  ".repeat(node.depth + 1);
        let type_hint = node
            .variable
            .type_name
            .as_ref()
            .map(|t| format!("  ({t})"))
            .unwrap_or_default();
        row(
            &mut lines,
            selected,
            format!(
                "{indent}{marker} {} = {}{type_hint}",
                node.variable.name, node.variable.value
            ),
            theme.foreground,
        );
    }

    // Watches.
    let section = Section::Watches;
    header(&mut lines, section, session.watches.len());
    if session.watches.is_empty() {
        row(
            &mut lines,
            false,
            "   (press w to add one)".to_string(),
            theme.gutter,
        );
    }
    for (i, watch) in session.watches.iter().enumerate() {
        let selected = ui.section == section && ui.selected(section) == i;
        if selected {
            selected_line = lines.len();
        }
        let value = watch
            .value
            .as_deref()
            .or(watch.error.as_deref())
            .unwrap_or("<not evaluated>");
        let color = if watch.error.is_some() {
            theme.error
        } else {
            theme.foreground
        };
        row(
            &mut lines,
            selected,
            format!("   {} = {value}", watch.expression),
            color,
        );
    }

    // Registers, only when the adapter provided a Registers scope.
    if crate::debug::section_visible(session, Section::Registers) {
        let section = Section::Registers;
        header(&mut lines, section, session.registers.len());
        if session.registers.is_empty() {
            row(&mut lines, false, "   (loading…)".to_string(), theme.gutter);
        }
        for (i, register) in session.registers.iter().enumerate() {
            let selected = ui.section == section && ui.selected(section) == i;
            if selected {
                selected_line = lines.len();
            }
            row(
                &mut lines,
                selected,
                format!("   {} = {}", register.name, register.value),
                theme.foreground,
            );
        }
    }

    // Disassembly, only when the adapter supports the request.
    if crate::debug::section_visible(session, Section::Disassembly) {
        let section = Section::Disassembly;
        header(&mut lines, section, session.disassembly.len());
        if session.disassembly.is_empty() {
            row(
                &mut lines,
                false,
                "   (no instruction pointer for this frame)".to_string(),
                theme.gutter,
            );
        }
        for (i, insn) in session.disassembly.iter().enumerate() {
            let selected = ui.section == section && ui.selected(section) == i;
            if selected {
                selected_line = lines.len();
            }
            let symbol = insn
                .symbol
                .as_ref()
                .map(|s| format!("  <{s}>"))
                .unwrap_or_default();
            row(
                &mut lines,
                selected,
                format!("   {}  {}{symbol}", insn.address, insn.instruction),
                theme.foreground,
            );
        }
    }

    (lines, selected_line)
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

/// Display column of `char_col` in `text`, expanding tabs.
fn display_col(text: &str, char_col: usize) -> usize {
    let mut col = 0usize;
    for (i, c) in text.chars().enumerate() {
        if i >= char_col {
            break;
        }
        if c == '\t' {
            col += TAB_WIDTH - (col % TAB_WIDTH);
        } else {
            col += UnicodeWidthChar::width(c).unwrap_or(0).max(1);
        }
    }
    col
}

/// Shortens `text` to at most `width` display cells, adding an ellipsis when
/// something was cut.
fn truncate_display(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0).max(1);
        if used + w > width {
            if width > 0 {
                out.push('…');
            }
            return out;
        }
        out.push(ch);
        used += w;
    }
    out
}

/// The bracket under (or just before) the caret and its partner, as character
/// indices. Strings and comments are not skipped, which keeps this dependency
/// free and predictable.
fn bracket_pair(app: &App) -> Option<(usize, usize)> {
    let doc = &app.editor().doc;
    let text: Vec<char> = doc.text().chars().collect();
    if text.is_empty() {
        return None;
    }
    let cursor = doc.cursor();
    let idx = if cursor < text.len() && is_bracket(text[cursor]) {
        cursor
    } else if cursor > 0 && is_bracket(text[cursor - 1]) {
        cursor - 1
    } else {
        return None;
    };
    let ch = text[idx];
    let (open, close) = match ch {
        '(' => ('(', ')'),
        '[' => ('[', ']'),
        '{' => ('{', '}'),
        ')' => ('(', ')'),
        ']' => ('[', ']'),
        '}' => ('{', '}'),
        _ => return None,
    };
    if ch == open {
        let mut depth = 0i32;
        for (i, &c) in text.iter().enumerate().skip(idx) {
            if c == open {
                depth += 1;
            } else if c == close {
                depth -= 1;
                if depth == 0 {
                    return Some((idx, i));
                }
            }
        }
    } else {
        let mut depth = 0i32;
        for i in (0..=idx).rev() {
            let c = text[i];
            if c == close {
                depth += 1;
            } else if c == open {
                depth -= 1;
                if depth == 0 {
                    return Some((i, idx));
                }
            }
        }
    }
    None
}

/// Whether `c` is one of the three bracket pairs.
fn is_bracket(c: char) -> bool {
    matches!(c, '(' | ')' | '[' | ']' | '{' | '}')
}

/// Small helper so cells can be addressed by (x, y).
struct Position2;
impl Position2 {
    fn xy(x: u16, y: u16) -> Position {
        Position::new(x, y)
    }
}

/// Draws the top bar with the app name and version.
fn draw_top_bar(app: &mut App, frame: &mut Frame, area: Rect) {
    let text = format!(" fast-text v{} ", env!("CARGO_PKG_VERSION"));
    let paragraph = Paragraph::new(Line::from(Span::styled(
        text,
        Style::default()
            .bg(app.theme.status_accent)
            .fg(app.theme.foreground)
            .add_modifier(Modifier::BOLD),
    )));
    frame.render_widget(paragraph, area);

    // A one-click Run button for the active buffer (`Ctrl+F5` does the same).
    let label = " ▶ Run  Ctrl+F5 ";
    let width = UnicodeWidthStr::width(label) as u16;
    app.run_hit = if area.width > width + 2 {
        let rect = Rect::new(area.x + area.width - width, area.y, width, 1);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                label,
                Style::default()
                    .bg(app.theme.selection)
                    .fg(app.theme.foreground)
                    .add_modifier(Modifier::BOLD),
            ))),
            rect,
        );
        rect
    } else {
        Rect::default()
    };
}

/// Turns styled terminal cells into one ratatui line.
fn terminal_line(cells: &[Cell]) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut pending = String::new();
    let mut style = Style::default();
    for cell in cells {
        if cell.ch == '\0' {
            continue;
        }
        let cell_style = cell.style();
        if cell_style != style && !pending.is_empty() {
            spans.push(Span::styled(std::mem::take(&mut pending), style));
        }
        style = cell_style;
        pending.push(cell.ch);
    }
    if !pending.is_empty() {
        spans.push(Span::styled(pending, style));
    }
    Line::from(spans)
}

/// Number of scrollable history rows in either console mode.
fn console_history_len(app: &App) -> usize {
    match app.shell.as_ref() {
        Some(shell) => shell.screen.scrollback_len(),
        None => app.console_output.len(),
    }
}

/// Draws the bottom console panel.
fn draw_console(app: &App, frame: &mut Frame, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let hint = " Alt+C close  ·  Ctrl+↑↓ scroll  ·  mouse wheel  ·  ↑↓ history ";
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Terminal ")
        .title(Line::from(hint).right_aligned())
        .border_style(Style::default().fg(app.theme.gutter))
        .title_style(Style::default().fg(app.theme.gutter));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    // Keep the rightmost column free for a scrollbar once there is history.
    let history = console_history_len(app);
    let has_bar = history > 0 && inner.width > 1;
    let text_width = inner.width - u16::from(has_bar);
    let text_area = Rect {
        x: inner.x,
        y: inner.y,
        width: text_width,
        height: inner.height,
    };

    if let Some(shell) = app.shell.as_ref() {
        // A real PTY shell: render its parsed screen, including colours.
        let lines: Vec<Line<'static>> = shell
            .screen
            .lines(app.terminal_scroll)
            .into_iter()
            .map(terminal_line)
            .collect();
        frame.render_widget(Paragraph::new(lines), text_area);
    } else {
        // Fallback line editor, used until the PTY is ready and in unit tests.
        let prompt_rows = inner.height.min(2) as usize;
        let scroll_rows = inner.height as usize - prompt_rows;
        let output = &app.console_output;
        let max_scroll = output.len().saturating_sub(scroll_rows);
        let scroll = app.terminal_scroll.min(max_scroll);
        let end = output.len() - scroll;
        let start = end.saturating_sub(scroll_rows);
        let mut lines: Vec<Line> = output[start..end]
            .iter()
            .map(|line| Line::from(line.as_str()))
            .collect();
        if prompt_rows >= 2 {
            lines.push(Line::from(Span::styled(
                app.console_prompt_header(),
                Style::default().fg(app.theme.gutter),
            )));
        }
        let lead = app.console_prompt_lead();
        lines.push(Line::from(vec![
            Span::styled(lead, Style::default().fg(app.theme.status_accent)),
            Span::raw(app.console_input.as_str()),
        ]));
        frame.render_widget(Paragraph::new(lines), text_area);
    }

    if has_bar {
        // `position` is the first visible history row. At the live end it sits
        // after all scrollback, so the thumb rests at the bottom of the track.
        let (content_length, position, viewport) = match app.shell.as_ref() {
            Some(shell) => {
                let rows = shell.screen.rows();
                (
                    history + rows,
                    history - app.terminal_scroll.min(history),
                    rows,
                )
            }
            None => {
                let prompt_rows = inner.height.min(2) as usize;
                let viewport = inner.height as usize - prompt_rows;
                (
                    history,
                    history - app.terminal_scroll.min(history),
                    viewport.max(1),
                )
            }
        };
        let mut state = ScrollbarState::new(content_length)
            .position(position)
            .viewport_content_length(viewport);
        let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_style(Style::default().fg(app.theme.gutter))
            .thumb_style(Style::default().fg(app.theme.status_accent));
        frame.render_stateful_widget(
            bar,
            Rect {
                x: inner.x + inner.width - 1,
                y: inner.y,
                width: 1,
                height: inner.height,
            },
            &mut state,
        );
    }
}

/// Places the terminal cursor at the end of the console input.
fn place_console_cursor(app: &App, frame: &mut Frame, area: Rect) {
    let inner_width = area.width.saturating_sub(2);
    if inner_width == 0 || area.height < 3 {
        return;
    }
    let inner_x = area.x + 1;
    let inner_y = area.y + 1;
    let inner_height = area.height - 2;
    let has_bar = console_history_len(app) > 0 && inner_width > 1;
    let text_width = inner_width - u16::from(has_bar);
    if let Some(shell) = app.shell.as_ref() {
        if app.terminal_scroll == 0 && shell.alive {
            let (col, row) = shell.screen.cursor();
            let x = inner_x + (col as u16).min(text_width - 1);
            let y = inner_y + (row as u16).min(inner_height - 1);
            frame.set_cursor_position((x, y));
        }
        return;
    }
    let lead = app.console_prompt_lead();
    let x = inner_x + lead.chars().count() as u16 + app.console_input.chars().count() as u16;
    let x = x.min(inner_x + text_width - 1);
    frame.set_cursor_position((x, inner_y + inner_height.saturating_sub(1)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn render(app: &mut App, w: u16, h: u16) -> String {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(app, f)).unwrap();
        format!("{}", terminal.backend())
    }

    #[test]
    fn the_run_button_is_drawn_and_clickable() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut app = App::new(vec![]);
        let out = render(&mut app, 80, 24);
        assert!(out.contains("Run"), "output was:\n{out}");
        assert!(app.run_hit.width > 0);

        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: app.run_hit.x + 1,
            row: app.run_hit.y,
            modifiers: KeyModifiers::NONE,
        });
        // The welcome buffer is untitled, so Run explains what is missing.
        assert!(app.is_error);
        assert!(app
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("Save the buffer first"));
    }

    #[test]
    fn renders_welcome_text_and_status() {
        let mut app = App::new(vec![]);
        let out = render(&mut app, 80, 24);
        assert!(out.contains("Welcome to Fast Text"), "output was:\n{out}");
        assert!(out.contains("untitled"));
        assert!(out.contains("Ln 1, Col 1"));
    }

    #[test]
    fn renders_the_update_dialog() {
        use crate::app::{UpdateButton, UpdateState};
        let mut app = App::new(vec![]);
        app.update = UpdateState::Available {
            tag: "v9.9.9".to_string(),
        };
        let out = render(&mut app, 80, 24);
        assert!(out.contains("Update available"), "output was:\n{out}");
        assert!(out.contains("v9.9.9"), "output was:\n{out}");
        assert!(out.contains("Yes, update"), "output was:\n{out}");
        // The buttons are recorded as click targets for `App::handle_mouse`.
        assert!(
            app.update_hits
                .iter()
                .any(|(_, button)| *button == UpdateButton::Yes),
            "no Yes button was registered"
        );
    }

    #[test]
    fn the_status_bar_shows_the_version() {
        let mut app = App::new(vec![]);
        let out = render(&mut app, 80, 24);
        assert!(
            out.contains(env!("CARGO_PKG_VERSION")),
            "output was:\n{out}"
        );
    }

    #[test]
    fn renders_split_panes_with_a_divider() {
        use crate::app::SplitDirection;
        let mut app = App::new(vec![]);
        app.split_active(SplitDirection::Horizontal);
        // Give the left pane distinct text so both panes can be identified.
        app.active = 0;
        app.handle_key(ratatui::crossterm::event::KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('L'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
        let out = render(&mut app, 80, 24);
        assert!(
            out.contains('│'),
            "a vertical divider should be drawn:\n{out}"
        );
        assert_eq!(
            app.editor_hits.len(),
            2,
            "each pane records its own hit area"
        );
        assert!(app.editor_hits.iter().any(|hit| hit.editor == 0));
        assert!(app.editor_hits.iter().any(|hit| hit.editor == 1));
    }

    #[test]
    fn folding_hides_lines_and_shows_a_marker() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new(vec![]);
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        app.editor_mut()
            .doc
            .insert_str("outer\n    hidden-line\nlast-line");
        app.editor_mut().doc.set_cursor(0);
        app.editor_mut().toggle_fold();
        let out = render(&mut app, 80, 24);
        assert!(out.contains("outer"), "output was:\n{out}");
        assert!(
            !out.contains("hidden-line"),
            "folded line leaked through:\n{out}"
        );
        assert!(out.contains("last-line"), "output was:\n{out}");
        assert!(out.contains("▸"), "missing fold marker:\n{out}");
    }

    #[test]
    fn diff_popup_renders_both_layouts() {
        use crate::diff::{DiffMode, DiffRow, DiffView, LineTag};
        use std::path::PathBuf;
        let mut app = App::new(vec![]);
        app.diff = Some(DiffView {
            path: PathBuf::from("/src/a.rs"),
            title: "a.rs".into(),
            rows: vec![
                DiffRow {
                    tag: LineTag::Context,
                    left: Some((1, "keep".into())),
                    right: Some((1, "keep".into())),
                },
                DiffRow {
                    tag: LineTag::Modified,
                    left: Some((2, "old".into())),
                    right: Some((2, "new".into())),
                },
                DiffRow {
                    tag: LineTag::Added,
                    left: None,
                    right: Some((3, "fresh".into())),
                },
                DiffRow {
                    tag: LineTag::Removed,
                    left: Some((3, "gone".into())),
                    right: None,
                },
            ],
            mode: DiffMode::Unified,
            ratio: 0.5,
            scroll: 0,
            added: 1,
            removed: 1,
            note: None,
        });
        let out = render(&mut app, 100, 30);
        assert!(out.contains("a.rs"), "output was:\n{out}");
        assert!(
            out.contains("old") && out.contains("new"),
            "output was:\n{out}"
        );
        assert!(out.contains("fresh"), "output was:\n{out}");

        app.diff.as_mut().unwrap().mode = DiffMode::SideBySide;
        let out = render(&mut app, 100, 30);
        assert!(out.contains("│"), "missing divider:\n{out}");
        assert!(
            out.contains("old") && out.contains("new"),
            "output was:\n{out}"
        );
    }

    #[test]
    fn renders_line_numbers_in_gutter() {
        let mut app = App::new(vec![]);
        let out = render(&mut app, 80, 24);
        // Welcome buffer has several lines; the gutter shows "1".."n".
        for n in 1..=6 {
            assert!(out.contains(&n.to_string()), "missing line {n} in:\n{out}");
        }
    }

    #[test]
    fn renders_typed_text_after_input() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new(vec![]);
        // Select all, delete, then type.
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        for c in "hello".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let out = render(&mut app, 80, 24);
        assert!(out.contains("hello"), "output was:\n{out}");
        // Dirty marker should be present in the status/title.
        assert!(out.contains("●"));
    }

    #[test]
    fn help_overlay_renders() {
        let mut app = App::new(vec![]);
        app.show_help = true;
        let out = render(&mut app, 80, 24);
        assert!(out.contains("Help"));
        assert!(out.contains("Ctrl+S"));
    }

    #[test]
    fn plugin_manager_overlay_renders() {
        let dir = std::env::temp_dir().join(format!("ft-plugins-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("demo.tw"),
            "# A demo plugin.\nfn tick() { insert(\"TW\") }\ncommand_with_desc(\"TextWrite tick\", \"tick\", \"tick\")\nbind(\"alt+9\", \"TextWrite tick\")\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("demo.rhai"),
            "// A Rhai demo.\nfn hi() {}\ncommand(\"Hi\", \"hi\");\nbind(\"alt+8\", \"Hi\");\n",
        )
        .unwrap();

        let mut app = App::new(vec![]);
        app.plugin_manager =
            crate::plugin_manager::PluginManager::discover(vec![dir.clone()], None);
        app.plugin_manager.open();
        let out = render(&mut app, 100, 30);
        assert!(out.contains("Manage Plugins"), "overlay missing:\n{out}");
        assert!(out.contains("demo.tw"), "tw plugin missing:\n{out}");
        assert!(out.contains("demo.rhai"), "rhai plugin missing:\n{out}");
        // The details pane describes the first entry (sorted: demo.rhai).
        assert!(out.contains("Rhai"), "kind missing:\n{out}");
        assert!(out.contains("Hi"), "command missing:\n{out}");
        assert!(out.contains("Alt+8"), "keybinding missing:\n{out}");

        // `d` asks for confirmation in the footer.
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.plugin_manager
            .handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        let out = render(&mut app, 100, 30);
        assert!(out.contains("Delete demo.rhai?"), "confirm missing:\n{out}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidebar_renders_the_folder_tree() {
        let dir = std::env::temp_dir().join(format!("ft-explorer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();

        let mut app = App::new(vec![]);
        app.sidebar.set_root(dir.clone());
        app.sidebar.show();
        let out = render(&mut app, 80, 24);
        assert!(out.contains("main.rs"), "tree not drawn:\n{out}");
        assert!(out.contains("src"), "directories not drawn:\n{out}");
        assert!(out.contains("ft-explorer-"), "folder title missing:\n{out}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn language_picker_overlay_renders_matches() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new(vec![]);
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL));
        for c in "zig".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        let out = render(&mut app, 80, 24);
        assert!(out.contains("Language:"), "output was:\n{out}");
        assert!(out.contains("Zig"), "output was:\n{out}");
    }

    /// Every foreground color present in the rendered buffer.
    fn fg_colors(app: &mut App, w: u16, h: u16) -> Vec<Color> {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(app, f)).unwrap();
        let buf = terminal.backend().buffer();
        let area = *buf.area();
        let mut out = Vec::new();
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                if let Some(cell) = buf.cell((x, y)) {
                    out.push(cell.fg);
                }
            }
        }
        out
    }

    #[test]
    fn highlights_tokens_on_lines_after_the_first() {
        // Regression: highlight spans are line-relative, so a token on line 3
        // must still be colored (previously only line 1 was).
        let mut app = App::new(vec![]);
        {
            let ed = app.editor_mut();
            ed.doc = fast_text_core::Document::from_str("plain\nplain\n// a comment\n");
            ed.language = fast_text_syntax::LanguageId::Rust;
        }
        let expected = app.theme.comment.fg.expect("comment has a color");
        let colors = fg_colors(&mut app, 80, 24);
        assert!(
            colors.contains(&expected),
            "comment color {expected:?} missing — tokens after line 1 are not highlighted"
        );
    }

    #[test]
    fn the_console_draws_a_scrollbar_for_history() {
        let mut app = App::new(vec![]);
        app.toggle_console();
        app.console_output = (0..30).map(|i| format!("old line {i}")).collect();
        let live = render(&mut app, 80, 16);
        assert!(live.contains('║'), "scrollbar track missing:\n{live}");
        assert!(live.contains('█'), "scrollbar thumb missing:\n{live}");

        app.terminal_scroll = 20;
        let older = render(&mut app, 80, 16);
        assert_ne!(live, older, "thumb did not move when scrolling history");
    }

    #[test]
    fn the_console_draws_a_two_line_prompt() {
        let mut app = App::new(vec![]);
        app.toggle_console();
        app.console_cwd = std::env::temp_dir();
        app.console_input = "echo hi".to_string();
        let out = render(&mut app, 80, 30);
        assert!(out.contains("┌──("), "prompt header missing:\n{out}");
        assert!(out.contains('㉿'), "prompt host glyph missing:\n{out}");
        assert!(out.contains("└─$ echo hi"), "prompt line missing:\n{out}");
        assert!(out.contains("Alt+C close"), "console hint missing:\n{out}");
    }
}

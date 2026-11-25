//! Drawing: tab bar, panes with headers, status and hint lines, and the menu, command line
//! and palette overlays.

use ratatui::layout::{Constraint, Layout as RLayout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use robotou_core::Pane;

use crate::app::{App, DockKind};
use crate::modes::{CmdLineState, GotoState, Mode, PaletteState, MENU_GLOBAL};

/// The rows of the screen: tab bar, body, status line and hint line.
pub struct Regions {
    /// Tab bar with the dock toggles.
    pub tabs: Rect,
    /// Panes.
    pub body: Rect,
    /// Tab name, focused pane and status message.
    pub status: Rect,
    /// Key hints, or the command line.
    pub hint: Rect,
}

/// Splits the screen into its four rows.
pub fn regions(area: Rect) -> Regions {
    let [tabs, body, status, hint] = RLayout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    Regions {
        tabs,
        body,
        status,
        hint,
    }
}

/// Draws one frame. Also records the screen size, which focus movement uses.
pub fn render(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    app.screen = area;
    let r = regions(area);
    let rects = app.pane_rects(area);
    let focused = app.focused_id();
    let numbers = app.numbered_panes();

    for (id, rect) in rects {
        let number = numbers.iter().position(|p| *p == id).map(|i| i + 1);
        if let Some(pane) = app.panes.get_mut(&id) {
            draw_pane(frame, rect, pane.as_mut(), number, id == focused);
        }
    }

    render_tab_bar(frame, r.tabs, app);
    render_status(frame, r.status, app);
    match &app.mode {
        Mode::CmdLine(state) => render_cmdline(frame, r.hint, r.status, state),
        _ => render_hint(frame, r.hint, app),
    }
    match &app.mode {
        Mode::Menu => render_menu(frame, r.body, app),
        Mode::Palette(state) => render_palette(frame, area, app, state),
        Mode::GotoFile(state) => render_goto(frame, area, state),
        _ => {}
    }
}

fn draw_pane(
    frame: &mut Frame,
    rect: Rect,
    pane: &mut dyn Pane,
    number: Option<usize>,
    focused: bool,
) {
    let title = pane.title();
    let header = match number {
        Some(n) => format!(" {n} {title} "),
        None => format!(" {title} "),
    };
    let border = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let title_style = if focused {
        border.add_modifier(Modifier::BOLD)
    } else {
        border
    };
    let block = Block::bordered()
        .border_style(border)
        .title(Line::styled(header, title_style));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    pane.render(inner, frame.buffer_mut(), focused);
}

fn render_tab_bar(frame: &mut Frame, area: Rect, app: &App) {
    let mut spans = Vec::new();
    let mut used = 0usize;
    for index in app.ws.visible_indices() {
        let number = app.ws.tab_number(index).unwrap_or(0);
        let name = &app.ws.tabs[index].name;
        let style = if index == app.ws.active {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let text = format!(" {number} {name} ");
        used += text.chars().count() + 1;
        spans.push(Span::styled(text, style));
        spans.push(Span::raw(" "));
    }

    let tab = app.ws.active_tab();
    let mut right = Vec::new();
    for kind in DockKind::ALL {
        let style = if kind.visible(tab) {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let text = format!(" {} ", kind.label());
        used += text.chars().count() + 1;
        right.push(Span::styled(text, style));
        right.push(Span::raw(" "));
    }

    let pad = (area.width as usize).saturating_sub(used);
    spans.push(Span::raw(" ".repeat(pad)));
    spans.extend(right);
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_status(frame: &mut Frame, area: Rect, app: &App) {
    let tab = &app.ws.active_tab().name;
    let title = app
        .panes
        .get(&app.focused_id())
        .map(|p| p.title())
        .unwrap_or_default();
    let mut text = format!(" {tab} · {title}");
    let status = app.panes.get(&app.focused_id()).and_then(|p| p.status());
    if let Some(status) = status {
        text.push_str(" · ");
        text.push_str(&status);
    }
    if let Some((message, _)) = &app.status {
        text.push_str(" · ");
        text.push_str(message);
    }
    let style = Style::default().fg(Color::Black).bg(Color::Gray);
    frame.render_widget(Paragraph::new(text).style(style), area);
}

fn render_hint(frame: &mut Frame, area: Rect, app: &App) {
    let chord = app
        .keymap
        .chord_for("palette.open")
        .unwrap_or_else(|| "Ctrl+Shift+A".to_string());
    let mut text = format!(" Esc menu · Esc / commands · {chord} actions");
    if let Some(pane) = app.panes.get(&app.focused_id()) {
        for (key, label) in pane.hints() {
            text.push_str(&format!(" · {key} {label}"));
        }
    }
    frame.render_widget(Paragraph::new(text), area);
}

fn render_cmdline(frame: &mut Frame, hint: Rect, status: Rect, state: &CmdLineState) {
    let line = format!("/{}", state.text());
    frame.render_widget(Paragraph::new(line), hint);
    frame.set_cursor_position((hint.x + 1 + state.cursor as u16, hint.y));

    if !state.completions.is_empty() {
        let mut spans = Vec::new();
        for (i, name) in state.completions.iter().enumerate() {
            let style = if i == state.completion_idx {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            spans.push(Span::styled(format!(" {name} "), style));
            spans.push(Span::raw(" "));
        }
        frame.render_widget(Clear, status);
        let style = Style::default().fg(Color::White).bg(Color::DarkGray);
        frame.render_widget(Paragraph::new(Line::from(spans)).style(style), status);
    }
}

fn render_menu(frame: &mut Frame, body: Rect, app: &App) {
    let mut lines: Vec<String> = app
        .menu_context()
        .iter()
        .map(|item| format!(" {:<8}{}", item.key, item.label))
        .collect();
    if !lines.is_empty() {
        lines.push(String::new());
    }
    lines.extend(
        MENU_GLOBAL
            .iter()
            .map(|(keys, label)| format!(" {keys:<8}{label}")),
    );

    let widest = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    let width = ((widest + 4) as u16).min(body.width);
    let height = ((lines.len() + 2) as u16).min(body.height);
    let area = Rect {
        x: body.right().saturating_sub(width),
        y: body.bottom().saturating_sub(height),
        width,
        height,
    };
    frame.render_widget(Clear, area);
    let block = Block::bordered().title(" menu ");
    let rows: Vec<Line> = lines.into_iter().map(Line::from).collect();
    frame.render_widget(Paragraph::new(rows).block(block), area);
}

fn render_palette(frame: &mut Frame, screen: Rect, app: &App, state: &PaletteState) {
    let items = app.palette_items(&state.query);
    let rows: Vec<String> = items
        .iter()
        .map(|spec| {
            let chord = app.keymap.chord_for(spec.id.as_str()).unwrap_or_default();
            format!("{:<28} {:<26} {chord}", spec.title, spec.id.as_str())
        })
        .collect();
    render_popup(
        frame,
        screen,
        " Command palette ",
        &state.query,
        &rows,
        state.selected,
    );
}

/// The go-to-file popup: the filtered project files, relative to the root.
fn render_goto(frame: &mut Frame, screen: Rect, state: &GotoState) {
    let rows: Vec<String> = state
        .matches()
        .into_iter()
        .map(|i| state.files[i].to_string_lossy().into_owned())
        .collect();
    render_popup(
        frame,
        screen,
        " Go to file ",
        &state.query,
        &rows,
        state.selected,
    );
}

/// A centred box with a query line and a list of rows; the selected row is reversed.
fn render_popup(
    frame: &mut Frame,
    screen: Rect,
    title: &str,
    query: &str,
    rows: &[String],
    selected: usize,
) {
    let width = screen.width.min(72);
    let height = screen.height.min(18);
    let area = Rect {
        x: screen.x + (screen.width - width) / 2,
        y: screen.y + (screen.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, area);
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines = vec![Line::from(format!("> {query}"))];
    let visible = inner.height.saturating_sub(1) as usize;
    let first = (selected + 1).saturating_sub(visible);
    for (i, text) in rows.iter().enumerate().skip(first).take(visible) {
        let style = if i == selected {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        lines.push(Line::styled(text.clone(), style));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

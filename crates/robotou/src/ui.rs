//! Drawing: tab bar, panes with headers, status and hint lines, and the menu, command line
//! and palette overlays.

use ratatui::layout::{Constraint, Layout as RLayout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Widget};
use ratatui::Frame;
use robotou_core::hitmap::contains;
use robotou_core::{Hit, HitMap, Pane};

use crate::app::{App, DockKind};
use crate::hintbar::{self, HintAction};
use crate::modes::{CmdLineState, GotoState, HostPickerState, Mode, PaletteState, MENU_GLOBAL};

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
    // Pane numbers are only shown while the shortcut menu is open, where 1-9 focuses a pane.
    let numbers = if matches!(app.mode, Mode::Menu) {
        app.numbered_panes()
    } else {
        Vec::new()
    };

    let mut hits = HitMap::new();
    for &(id, rect) in &rects {
        hits.push(rect, Hit::Pane(id));
        let number = numbers.iter().position(|p| *p == id).map(|i| i + 1);
        if let Some(pane) = app.panes.get_mut(&id) {
            draw_pane(frame, rect, r.body, pane.as_mut(), number, id == focused);
        }
    }

    for (rect, hit) in render_tab_bar(frame, r.tabs, app) {
        hits.push(rect, hit);
    }
    // Dividers go last so that they win over the borders they cover.
    for (id, boundary, _) in app.dividers(area) {
        hits.push(boundary, Hit::Divider(id));
    }
    app.hitmap = hits;

    let cut = render_status(frame, r.status, app);
    let hint_targets = match &app.mode {
        Mode::CmdLine(state) => {
            render_cmdline(frame, r.hint, app, state);
            Vec::new()
        }
        _ => {
            let targets = render_hint(frame, r.hint, app);
            if cut {
                render_message(frame, r.status, app);
            }
            targets
        }
    };
    app.hint_targets = hint_targets;
    match &app.mode {
        Mode::Menu => render_menu(frame, r.body, app),
        Mode::Context(menu) => crate::context_menu::render(frame, area, menu),
        Mode::Palette(state) => render_palette(frame, area, app, state),
        Mode::GotoFile(state) => render_goto(frame, area, state),
        Mode::HostPicker(state) => render_host_picker(frame, area, state),
        Mode::Ports(state) => render_ports(frame, area, app, state),
        Mode::Workspaces(state) => render_workspace_picker(frame, area, state),
        _ => {}
    }
}

/// Where a pane's parts go: a header row with its title and a rule, which also separates it from
/// a pane above, a `│` on its right edge when another pane is to its right, and the rest, one
/// column in from the left so text does not touch the line before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chrome {
    pub header: Rect,
    /// The column of the right border, when there is one.
    pub border: Option<Rect>,
    pub inner: Rect,
}

/// The chrome of a pane at `rect` in the panes' `body`.
pub fn chrome(rect: Rect, body: Rect) -> Chrome {
    let has_border = rect.right() < body.right() && rect.width >= 2;
    let width = rect.width.saturating_sub(u16::from(has_border));
    let header = Rect::new(rect.x, rect.y, rect.width, rect.height.min(1));
    let border = has_border.then(|| {
        Rect::new(
            rect.right() - 1,
            rect.y + 1,
            1,
            rect.height.saturating_sub(1),
        )
    });
    let pad = u16::from(width >= 2);
    let inner = Rect::new(
        rect.x + pad,
        rect.y + 1,
        width - pad,
        rect.height.saturating_sub(1),
    );
    Chrome {
        header,
        border,
        inner,
    }
}

fn draw_pane(
    frame: &mut Frame,
    rect: Rect,
    body: Rect,
    pane: &mut dyn Pane,
    number: Option<usize>,
    focused: bool,
) {
    let parts = chrome(rect, body);
    let title = pane.title();
    let label = match number {
        Some(n) => format!(" {n} {title} "),
        None => format!(" {title} "),
    };
    let line_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let title_style = if focused {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    let buf = frame.buffer_mut();
    if parts.header.height > 0 {
        let used = unicode_width::UnicodeWidthStr::width(label.as_str()) as u16;
        let mut spans = vec![Span::styled(label, title_style)];
        let mut rule = parts.header.width.saturating_sub(used) as usize;
        let corner = parts.border.map(|_| {
            rule = rule.saturating_sub(1);
            // `┤` joins the border of a pane above; `┐` starts one.
            if rect.y > body.y {
                "┤"
            } else {
                "┐"
            }
        });
        spans.push(Span::styled("─".repeat(rule), line_style));
        if let Some(corner) = corner {
            spans.push(Span::styled(corner, line_style));
        }
        Paragraph::new(Line::from(spans)).render(parts.header, buf);
    }
    if let Some(border) = parts.border {
        for y in border.top()..border.bottom() {
            if let Some(cell) = buf.cell_mut((border.x, y)) {
                cell.set_symbol("│").set_style(line_style);
            }
        }
    }
    pane.render(parts.inner, buf, focused);
}

/// Adds one label followed by a space at column `x` of row `y`. Returns the column after it.
fn push_label(
    spans: &mut Vec<Span<'_>>,
    hits: &mut Vec<(Rect, Hit)>,
    x: u16,
    y: u16,
    text: String,
    style: Style,
    hit: Hit,
) -> u16 {
    let width = text.chars().count() as u16;
    hits.push((
        Rect {
            x,
            y,
            width,
            height: 1,
        },
        hit,
    ));
    spans.push(Span::styled(text, style));
    spans.push(Span::raw(" "));
    x.saturating_add(width + 1)
}

/// Draws the tab bar and returns the rectangle of every tab label and dock toggle.
fn render_tab_bar(frame: &mut Frame, area: Rect, app: &App) -> Vec<(Rect, Hit)> {
    let mut tabs = vec![(
        " ≡ ".to_string(),
        Style::default().add_modifier(Modifier::BOLD),
        Hit::MainMenu,
    )];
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
        tabs.push((format!(" {number} {name} "), style, Hit::Tab(index)));
    }

    let tab = app.ws.active_tab();
    let mut docks = Vec::new();
    for kind in DockKind::ALL {
        let style = if kind.visible(tab) {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        docks.push((
            format!(" {} ", kind.label()),
            style,
            Hit::DockToggle(kind.label()),
        ));
    }

    let used: usize = tabs
        .iter()
        .chain(&docks)
        .map(|(text, _, _)| text.chars().count() + 1)
        .sum();
    let pad = (area.width as usize).saturating_sub(used);

    let mut spans = Vec::new();
    let mut hits = Vec::new();
    let mut x = area.x;
    for (text, style, hit) in tabs {
        x = push_label(&mut spans, &mut hits, x, area.y, text, style, hit);
    }
    spans.push(Span::raw(" ".repeat(pad)));
    x = x.saturating_add(pad as u16);
    for (text, style, hit) in docks {
        x = push_label(&mut spans, &mut hits, x, area.y, text, style, hit);
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
    hits
}

/// Draws the status line. Returns whether it cut the transient message short.
fn render_status(frame: &mut Frame, area: Rect, app: &App) -> bool {
    let tab = &app.ws.active_tab().name;
    let title = app
        .panes
        .get(&app.focused_id())
        .map(|p| p.status_title())
        .unwrap_or_default();
    let mut text = format!(" {tab} · {title}");
    let status = app.panes.get(&app.focused_id()).and_then(|p| p.status());
    if let Some(status) = status {
        text.push_str(" · ");
        text.push_str(&status);
    }
    // Remote files not on the host come first, then a transient message, then the connection,
    // which shows whatever has focus and is long: otherwise a narrow terminal would cut off
    // "saved to the host" and the like. A message that only repeats the connection is not doubled.
    if let Some(files) = app.remote.files_status() {
        text.push_str(" · ");
        text.push_str(&files);
    }
    let remote = app.remote.status(std::time::Instant::now());
    if let Some((message, _)) = &app.status {
        if remote.as_deref() != Some(message.as_str()) {
            text.push_str(" · ");
            // One line here; a longer message shows in full above (render_message).
            text.push_str(&message.replace('\n', " ⏎ "));
        }
    }
    if let Some(remote) = &remote {
        text.push_str(" · ");
        text.push_str(remote);
    }
    let cut = app.status.as_ref().is_some_and(|(message, _)| {
        message.contains('\n')
            || unicode_width::UnicodeWidthStr::width(text.as_str()) > area.width as usize
    });
    let style = Style::default().fg(Color::Black).bg(Color::Gray);
    frame.render_widget(Paragraph::new(text).style(style), area);
    cut
}

/// The mode's name, in a colour of its own: the main one for `WORK`, a second for the modes that
/// take keys away from the pane.
fn mode_label(mode: &Mode) -> Span<'static> {
    let bg = match mode {
        Mode::Normal => Color::Cyan,
        _ => Color::Yellow,
    };
    Span::styled(
        format!(" {} ", mode.label()),
        Style::default()
            .fg(Color::Black)
            .bg(bg)
            .add_modifier(Modifier::BOLD),
    )
}

fn render_hint(frame: &mut Frame, area: Rect, app: &App) -> Vec<(Rect, HintAction)> {
    let label = mode_label(&app.mode);
    let (mut spans, targets) = hintbar::spans(app, area, hintbar::mode_width(&app.mode));
    spans.insert(0, label);
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
    targets
}

/// The command bar: as many rows as its text takes (wrapped, and at its newlines), up to a third
/// of the screen, growing upward over the bottom of the panes; Tab's candidates above it.
fn render_cmdline(frame: &mut Frame, hint: Rect, app: &App, state: &CmdLineState) {
    let label = mode_label(&app.mode);
    // The label and ` /` (or the pane's prompt, for plain text) before the first row; the rows
    // after it line up under the text.
    // Commands show the focused pane's name, whose commands can be typed without it.
    let prompt = match state.plain {
        Some((name, _)) => format!(" {name}› "),
        None => match app.focused_kind().scope() {
            Some(scope) => format!(" {scope}: "),
            None => " : ".to_string(),
        },
    };
    let indent = label.width() + unicode_width::UnicodeWidthStr::width(prompt.as_str());
    let columns = (hint.width as usize).saturating_sub(indent).max(1);
    let rows = crate::cmdbar::rows(&state.text, columns);
    let (row, column) = crate::cmdbar::cursor(&state.text, &rows, state.cursor);
    let most = (frame.area().height as usize / 3).max(1);
    let height = rows.len().min(most);
    let top = row.saturating_sub(height - 1).min(rows.len() - height);
    let area = Rect {
        x: hint.x,
        y: hint.bottom().saturating_sub(height as u16),
        width: hint.width,
        height: height as u16,
    };
    // The keys go at the right end of the last row, dimmed, when the text leaves room for them.
    let keys: Vec<String> = app
        .mode
        .keys()
        .iter()
        .map(|(k, l)| format!("{k} {l}"))
        .collect();
    let keys = format!("{} ", keys.join(" · "));
    let mut lines = Vec::new();
    for (i, range) in rows.iter().enumerate().skip(top).take(height) {
        let text: String = state.text[range.clone()].iter().collect();
        let mut spans = if i == 0 {
            vec![label.clone(), Span::raw(prompt.clone())]
        } else {
            vec![Span::raw(" ".repeat(indent))]
        };
        let mut used = indent + unicode_width::UnicodeWidthStr::width(text.as_str());
        spans.push(Span::raw(text));
        // The rest of the highlighted suggestion, dimmed after the cursor at the end.
        if i == rows.len() - 1 {
            if let Some(ghost) = state.ghost() {
                let room = (hint.width as usize).saturating_sub(used);
                let ghost: String = ghost.chars().take(room).collect();
                used += unicode_width::UnicodeWidthStr::width(ghost.as_str());
                spans.push(Span::styled(ghost, Style::default().fg(Color::DarkGray)));
            }
        }
        let room = (hint.width as usize).saturating_sub(used);
        if i == top + height - 1 && room >= keys.chars().count() + 2 {
            spans.push(Span::raw(" ".repeat(room - keys.chars().count())));
            spans.push(Span::styled(
                keys.clone(),
                Style::default().fg(Color::DarkGray),
            ));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines), area);
    frame.set_cursor_position((
        hint.x + (indent + column) as u16,
        area.y + (row - top) as u16,
    ));

    render_suggestions(frame, area, hint.x + indent as u16, state);
}

/// What the typed text can become, in a list just above the command bar, starting under the
/// typed text: the suggestions with their details dimmed, the highlighted one reversed; or,
/// once the command is known, its arguments and title.
fn render_suggestions(frame: &mut Frame, bar: Rect, x: u16, state: &CmdLineState) {
    let width = unicode_width::UnicodeWidthStr::width;
    let rows: Vec<(String, String, bool)> = if !state.suggestions.is_empty() {
        state
            .suggestions
            .iter()
            .enumerate()
            .map(|(i, s)| (s.label.clone(), s.detail.clone(), i == state.selected))
            .collect()
    } else if let Some(signature) = &state.signature {
        vec![(String::new(), signature.clone(), false)]
    } else {
        return;
    };
    let height = (rows.len() as u16).min(bar.y);
    if height == 0 {
        return;
    }
    let label_width = rows.iter().map(|r| width(r.0.as_str())).max().unwrap_or(0);
    let full = rows
        .iter()
        .map(|r| label_width + width(r.1.as_str()) + 4)
        .max()
        .unwrap_or(0) as u16;
    let screen = frame.area();
    let w = full.min(screen.width);
    let x = x.saturating_sub(1).min(screen.right().saturating_sub(w));
    let area = Rect {
        x,
        y: bar.y - height,
        width: w,
        height,
    };
    let base = Style::default().fg(Color::White).bg(Color::DarkGray);
    let lines: Vec<Line> = rows
        .into_iter()
        .take(height as usize)
        .map(|(label, detail, selected)| {
            let style = if selected {
                base.add_modifier(Modifier::REVERSED)
            } else {
                base
            };
            let pad = " ".repeat(label_width - width(label.as_str()));
            let gap = if label.is_empty() { " " } else { "  " };
            Line::from(vec![
                Span::styled(format!(" {label}{pad}"), style),
                Span::styled(format!("{gap}{detail} "), base.fg(Color::Gray)),
            ])
        })
        .collect();
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).style(base), area);
}

/// A message the status line cut short (too long, or of several lines) in full above it, up to
/// a third of the screen, while it lasts.
fn render_message(frame: &mut Frame, status: Rect, app: &App) {
    let Some((message, _)) = &app.status else {
        return;
    };
    let text: Vec<char> = message.chars().collect();
    let columns = (status.width as usize).saturating_sub(2).max(1);
    let rows = crate::cmdbar::rows(&text, columns);
    if status.y == 0 {
        return;
    }
    let most = (frame.area().height as usize / 3).max(1);
    let height = rows.len().min(most).min(status.y as usize);
    let area = Rect {
        y: status.y - height as u16,
        height: height as u16,
        ..status
    };
    let lines: Vec<Line> = rows
        .iter()
        .take(height)
        .map(|r| Line::raw(format!(" {}", text[r.clone()].iter().collect::<String>())))
        .collect();
    frame.render_widget(Clear, area);
    let style = Style::default().fg(Color::Black).bg(Color::Gray);
    frame.render_widget(Paragraph::new(lines).style(style), area);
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
    let title = if state.is_loading() {
        " Go to file (loading…) "
    } else {
        " Go to file "
    };
    render_popup(frame, screen, title, &state.query, &rows, state.selected);
}

fn render_workspace_picker(
    frame: &mut Frame,
    screen: Rect,
    state: &crate::workspaces::PickerState,
) {
    let rows: Vec<String> = state
        .matches()
        .into_iter()
        .map(|i| state.choices[i].label())
        .collect();
    render_popup(
        frame,
        screen,
        " Open a workspace (Del removes) ",
        &state.query,
        &rows,
        state.selected,
    );
}

fn render_ports(frame: &mut Frame, screen: Rect, app: &App, state: &crate::ports::PortsState) {
    let mut rows: Vec<String> = crate::ports::rows(state, &app.forward_rows())
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    if let Some(note) = &state.note {
        rows.push(format!("  ({note})"));
    }
    render_popup(
        frame,
        screen,
        " Ports on the host — Enter forwards here or stops ",
        &state.query,
        &rows,
        state.selected,
    );
}

fn render_host_picker(frame: &mut Frame, screen: Rect, state: &HostPickerState) {
    let mut rows: Vec<String> = state.rows().into_iter().map(|h| h.label).collect();
    if rows.is_empty() {
        // Nothing to choose yet: a hint, which Enter and clicks ignore (there is no row).
        rows.push("type user@host, or add a Host to ~/.ssh/config".into());
    }
    render_popup(
        frame,
        screen,
        " Connect to host ",
        &state.query,
        &rows,
        state.selected,
    );
}

/// The box of a popup (palette, go-to-file) centred on `screen`.
pub fn popup_area(screen: Rect) -> Rect {
    let width = screen.width.min(72);
    let height = screen.height.min(18);
    Rect {
        x: screen.x + (screen.width - width) / 2,
        y: screen.y + (screen.height - height) / 2,
        width,
        height,
    }
}

/// The first list row shown in a popup with `visible` rows, so that `selected` is the last one
/// when the list does not fit.
fn popup_first(selected: usize, visible: usize) -> usize {
    (selected + 1).saturating_sub(visible)
}

/// The index of the list row of popup `area` under cell `(x, y)`, if that cell is a row of
/// the list (the query line is not one). `count` is the number of rows in the list.
pub fn popup_row_at(area: Rect, selected: usize, count: usize, x: u16, y: u16) -> Option<usize> {
    let inner = Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    if !contains(inner, x, y) || y == inner.y {
        return None;
    }
    let visible = inner.height.saturating_sub(1) as usize;
    let index = popup_first(selected, visible) + usize::from(y - inner.y - 1);
    (index < count).then_some(index)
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
    let area = popup_area(screen);
    frame.render_widget(Clear, area);
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines = vec![Line::from(format!("> {query}"))];
    let visible = inner.height.saturating_sub(1) as usize;
    let first = popup_first(selected, visible);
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

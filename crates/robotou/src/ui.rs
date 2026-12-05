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
use crate::modes::{HostPickerState, Mode};
use robotou_core::i18n::tr;

/// The rows of the screen: tab bar, body, the input row and the status bar.
pub struct Regions {
    /// Tab bar with the dock toggles.
    pub tabs: Rect,
    /// Panes.
    pub body: Rect,
    /// The status bar, the last row: the mode, where you are, then messages and the connection.
    pub status: Rect,
    /// The input row above it: key hints, or the command line (with the command drawer above).
    pub hint: Rect,
}

/// Splits the screen into its four rows.
pub fn regions(area: Rect) -> Regions {
    let [tabs, body, hint, status] = RLayout::vertical([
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

    let mut hits = HitMap::new();
    for &(id, rect) in &rects {
        hits.push(rect, Hit::Pane(id));
        if let Some(pane) = app.panes.get_mut(&id) {
            draw_pane(frame, rect, r.body, pane.as_mut(), None, id == focused);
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
    let hint_targets = render_hint(frame, r.hint, app);
    if cut {
        render_message(frame, r.hint, app);
    }
    app.hint_targets = hint_targets;
    app.palette_targets = match &app.mode {
        Mode::Palette(state) => crate::palette_view::render(frame, area, state),
        _ => (Rect::default(), Vec::new()),
    };
    match &app.mode {
        Mode::Context(menu) => crate::context_menu::render(frame, area, menu),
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
/// The status bar: the mode badge and where you are (tab › pane · the pane's own status) on the
/// left; on the right, remote files not yet on the host, the last message (highlighted, so it
/// is not mistaken for the place) and the connection. Returns whether the message was cut
/// short, so it is also shown in full above.
fn render_status(frame: &mut Frame, area: Rect, app: &App) -> bool {
    let width = unicode_width::UnicodeWidthStr::width;
    let bar = Style::default().fg(Color::Black).bg(Color::Gray);
    let tab = &app.ws.active_tab().name;
    let title = app
        .panes
        .get(&app.focused_id())
        .map(|p| p.status_title())
        .unwrap_or_default();
    let mut place = format!(" {tab} › {title}");
    if let Some(status) = app.panes.get(&app.focused_id()).and_then(|p| p.status()) {
        place.push_str(" · ");
        place.push_str(tr(&status));
    }
    let badge = mode_label(&app.mode);
    let remote = app.remote.status(std::time::Instant::now());
    // A message that only repeats the connection is not doubled.
    let message = app
        .status
        .as_ref()
        .map(|(m, _)| m.replace('\n', " ⏎ "))
        .filter(|m| remote.as_deref() != Some(m.as_str()));
    // While a message shows, the connection keeps only its first part, so the message fits.
    let remote = match (&message, remote) {
        (Some(_), Some(r)) => Some(r.split(" · ").next().unwrap_or_default().to_string()),
        (_, r) => r,
    };
    let mut right: Vec<Span> = Vec::new();
    if let Some(files) = app.remote.files_status() {
        right.push(Span::styled(format!(" {files} "), bar));
    }
    let total = area.width as usize;
    let fixed = badge.width()
        + 12
        + right.iter().map(|s| s.width()).sum::<usize>()
        + remote.as_deref().map_or(0, |r| width(r) + 3);
    let mut cut = app.status.as_ref().is_some_and(|(m, _)| m.contains('\n'));
    if let Some(message) = message {
        let room = total.saturating_sub(fixed).max(8);
        let shown = if width(message.as_str()) + 2 > room {
            cut = true;
            let mut out: String = String::new();
            for c in message.chars() {
                if width(out.as_str()) + 4 > room {
                    break;
                }
                out.push(c);
            }
            out + "…"
        } else {
            message
        };
        right.push(Span::styled(
            format!(" {shown} "),
            Style::default().fg(Color::Black).bg(Color::Yellow),
        ));
    }
    if let Some(remote) = &remote {
        right.push(Span::styled(format!(" │ {remote} "), bar));
    }
    let right_width: usize = right.iter().map(|s| s.width()).sum();
    let left_room = total.saturating_sub(badge.width() + right_width);
    let mut left = String::new();
    for c in place.chars() {
        if width(left.as_str()) + 2 > left_room {
            left.push('…');
            break;
        }
        left.push(c);
    }
    let pad = left_room.saturating_sub(width(left.as_str()));
    let mut spans = vec![
        badge,
        Span::styled(left, bar),
        Span::styled(" ".repeat(pad), bar),
    ];
    spans.extend(right);
    frame.render_widget(Paragraph::new(Line::from(spans)).style(bar), area);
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
        format!(" {} ", tr(mode.label())),
        Style::default()
            .fg(Color::Black)
            .bg(bg)
            .add_modifier(Modifier::BOLD),
    )
}

/// The input row while no input layer is open: what keys do now. The mode is on the status bar.
fn render_hint(frame: &mut Frame, area: Rect, app: &App) -> Vec<(Rect, HintAction)> {
    let (spans, targets) = hintbar::spans(app, area, 0);
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
    targets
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
        rows.push(tr("type user@host, or add a Host to ~/.ssh/config").into());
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
    let block = Block::bordered().title(format!(" {} ", tr(title.trim())));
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

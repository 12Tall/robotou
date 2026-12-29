//! Drawing: tab bar, panes with headers, status and hint lines, and the menu, command line
//! and palette overlays.

use ratatui::layout::{Constraint, Layout as RLayout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Widget};
use ratatui::Frame;
use robotou_core::hitmap::contains;
use robotou_core::{Hit, HitMap, Pane, PaneId};
use unicode_width::UnicodeWidthStr as _;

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

/// Splits the screen into its four rows; with `hint_row` false (`[ui] hints = "off"`) the hint
/// row has no height and the panes get its line. The status bar is 2 rows high on normal
/// terminals and falls back gracefully to 1 row on tiny terminals (`height < 5`).
pub fn regions(area: Rect, hint_row: bool) -> Regions {
    let status_height = if area.height < 5 {
        area.height.min(1)
    } else {
        2
    };
    let [tabs, body, hint, status] = RLayout::vertical([
        Constraint::Length(if area.height >= 12 { 2 } else { 1 }),
        Constraint::Min(0),
        Constraint::Length(u16::from(hint_row)),
        Constraint::Length(status_height),
    ])
    .areas(area);
    Regions {
        tabs,
        body,
        status,
        hint,
    }
}

pub(crate) fn workspace_regions(screen: Rect, app: &App) -> Regions {
    let mut r = regions(screen, app.hint_row());
    if app.desk.has_bar(screen) {
        r.body.y += 1;
        r.body.height = r.body.height.saturating_sub(1);
    }
    r
}

/// Where an open box is drawn: its frame, and the pane's part inside it.
pub struct ModalArea {
    pub outer: Rect,
    pub inner: Rect,
}

/// The box of a launcher: most of the body, centred, with a border.
pub fn modal_area(screen: Rect, hint_row: bool) -> ModalArea {
    let body = regions(screen, hint_row).body;
    let width = (body.width.saturating_mul(9) / 10).max(body.width.min(40));
    let height = (body.height.saturating_mul(9) / 10).max(body.height.min(10));
    let outer = Rect::new(
        body.x + (body.width - width) / 2,
        body.y + (body.height - height) / 2,
        width,
        height,
    );
    let inner = robotou_core::theme::window_block().inner(outer);
    ModalArea { outer, inner }
}

pub(crate) fn window_area(screen: Rect, app: &App) -> ModalArea {
    let mut area = modal_area(screen, app.hint_row());
    if matches!(
        app.modal,
        Some(crate::app::Launcher::Addon(_) | crate::app::Launcher::Db)
    ) && area.outer.bottom() < regions(screen, app.hint_row()).body.bottom()
    {
        area.outer.height += 1;
        area.inner.height += 1;
    }
    area
}
pub(crate) fn modal_content(app: &App) -> Rect {
    let mut r = window_area(app.screen, app).inner;
    if matches!(
        app.modal,
        Some(crate::app::Launcher::Addon(_) | crate::app::Launcher::Db)
    ) && r.height >= 3
        && r.width >= 6
    {
        r.y += 1;
        r.height -= 1;
    }
    r
}

fn addon_strip(frame: &mut Frame, app: &mut App, hits: &mut HitMap, r: Rect) {
    let Some(menu) = app.addon_menu() else { return };
    let style = Style::default().bg(Color::DarkGray).fg(Color::White);
    let arrow = style.fg(Color::Cyan);
    let mut x = r.x;
    let mut first = app.addon_offset.min(menu.items.len().saturating_sub(1));
    // A wider window takes scrolled-off actions back instead of leaving an empty end.
    let mut tail: usize = menu.items[first..]
        .iter()
        .map(|item| tr(&item.label).width() + 3)
        .sum();
    while first > 0 {
        tail += tr(&menu.items[first - 1].label).width() + 3;
        // The last action has no gap after it.
        if usize::from(first > 1) + tail > r.width as usize + 1 {
            break;
        }
        first -= 1;
    }
    app.addon_offset = first;
    let mut draw = |x: u16, width: u16, label: &str, hit: Hit, style: Style| {
        let area = Rect::new(x, r.y, width, 1);
        frame.render_widget(Paragraph::new(label).style(style), area);
        hits.push(area, hit);
    };
    if first > 0 {
        draw(x, 1, "‹", Hit::AddonScroll(false), arrow);
        x += 1;
    }
    for (i, item) in menu.items.iter().enumerate().skip(first) {
        let label = tr(&item.label);
        let room = r
            .right()
            .saturating_sub(x + u16::from(i + 1 < menu.items.len()));
        if room < 3 || (i > first && label.width() + 2 > room as usize) {
            draw(r.right() - 1, 1, "›", Hit::AddonScroll(true), arrow);
            break;
        }
        let text = format!(" {} ", robotou_core::cells::cut(label, room as usize - 2));
        let width = text.width() as u16;
        draw(
            x,
            width,
            &text,
            Hit::AddonAction(item.command.as_str().into()),
            style,
        );
        x += width + 1;
    }
}

/// The panes of the open box on screen: each pane's place and the part inside its header. A box
/// of one pane fills the box, without a header.
pub fn box_panes(app: &App) -> Vec<(PaneId, Rect, Rect)> {
    let inner = modal_content(app);
    let rects = app.box_rects();
    if let [(id, _)] = rects.as_slice() {
        return vec![(*id, inner, inner)];
    }
    rects
        .into_iter()
        .map(|(id, rect)| (id, rect, chrome(rect, inner).inner))
        .collect()
}

/// Draws the open box over the body and records what a click hits there. Returns where the
/// typing caret is, when the focused pane of the box shows one.
fn render_modal(
    frame: &mut Frame,
    app: &mut App,
    hits: &mut HitMap,
) -> Option<ratatui::layout::Position> {
    let launcher = app.modal?;
    let focused = app.modal_pane()?;
    let application_focused = app.application_focused();
    if let Some(area) = app.boxes.get_mut(&launcher) {
        area.layout.show(focused);
    }
    let screen = frame.area();
    let body = regions(screen, app.hint_row()).body;
    let ModalArea { outer, inner } = window_area(screen, app);
    hits.push(body, Hit::Backdrop);
    frame.render_widget(Clear, outer);
    let heading = if launcher == crate::app::Launcher::Messages {
        app.panes.get(&focused)?.title()
    } else {
        tr(launcher.word()).to_string()
    };
    let mut title = format!(" {} {heading} · {} ", launcher.symbol(), tr("Esc closes"));
    // Drop the hint before the name, and cut the name rather than run into the corner.
    let title_room = usize::from(outer.width.saturating_sub(2));
    if title.width() > title_room {
        let short = format!("{} {heading}", launcher.symbol());
        title = format!(
            " {} ",
            robotou_core::cells::cut(&short, title_room.saturating_sub(2))
        );
    }
    frame.render_widget(robotou_core::theme::window_block().title(title), outer);
    hits.push(outer, Hit::Pane(focused));
    let content = modal_content(app);
    if content.y > inner.y {
        addon_strip(frame, app, hits, inner);
    }
    let inner = content;
    let panes = box_panes(app);
    let alone = panes.len() == 1;
    let mut caret = None;
    let mut controls = Vec::new();
    for (id, rect, pane_inner) in panes {
        hits.push(rect, Hit::Pane(id));
        let mut bars = Vec::new();
        if alone {
            if let Some(pane) = app.panes.get_mut(&id) {
                pane.render(
                    pane_inner,
                    frame.buffer_mut(),
                    application_focused,
                    &mut bars,
                );
            }
        } else {
            let stack = app
                .boxes
                .get(&launcher)
                .map(|area| area.layout.stack_of(id))
                .unwrap_or_default();
            let tabs: Vec<(PaneId, String)> = if app.can_close(id) || stack.len() > 1 {
                stack
                    .iter()
                    .filter_map(|p| app.panes.get(p).map(|pane| (*p, pane.title())))
                    .collect()
            } else {
                Vec::new()
            };
            if let Some(pane) = app.panes.get_mut(&id) {
                let (pane_controls, pane_bars) = draw_pane(
                    frame,
                    rect,
                    inner,
                    pane.as_mut(),
                    (id, &tabs),
                    application_focused && id == focused,
                );
                controls.extend(pane_controls);
                bars = pane_bars;
            }
        }
        app.scrollbars_drawn
            .extend(bars.into_iter().map(|bar| (id, bar)));
        let at = robotou_core::caret::take(frame.buffer_mut(), rect);
        if id == focused {
            caret = at;
        }
    }
    for (rect, hit) in controls {
        hits.push(rect, hit);
    }
    caret
}

/// Draws one frame. Also records the screen size, which focus movement uses.
pub fn render(frame: &mut Frame, app: &mut App) {
    render_window(frame, app, None);
}

/// Space shared by the window manager controls and the workspace's menu row.
pub(crate) struct WindowTitle<'a> {
    pub name: &'a str,
    pub buttons: u16,
    pub drag: std::ops::Range<u16>,
}

pub(crate) fn render_window(frame: &mut Frame, app: &mut App, title: Option<&mut WindowTitle<'_>>) {
    let area = frame.area();
    #[cfg(any(target_os = "linux", windows))]
    if app.desk.away() {
        crate::resident::popout::placeholder(frame, app);
        return;
    }
    if app.screen != area {
        match &mut app.mode {
            Mode::Confirm(state) => state.on_resize(area),
            Mode::TransferConfirm(state) => state.on_resize(area),
            _ => {}
        }
        app.screen = area;
    }
    if let Some(viewer) = &mut app.inline_image {
        viewer.render(frame, app.image_display);
        return;
    }
    app.settle_modal();
    robotou_core::scrollbar::set_enabled(app.scrollbars);
    let r = workspace_regions(area, app);
    app.desk.render(frame, r.tabs.bottom());
    // The focused pane of the main area is the one its stack shows.
    {
        let tab = app.ws.active_tab_mut();
        let focus = tab.focus;
        tab.layout.show(focus);
    }
    let rects = app.pane_rects(area);
    let focused = app.focused_id();
    let application_focused = app.application_focused();

    let mut hits = HitMap::new();
    let mut input_at = None;
    app.scrollbars_drawn.clear();
    // Tabs and buttons in the panes' headers.
    let mut controls = Vec::new();
    for &(id, rect) in &rects {
        if id == app.docks.terminal {
            let opening = app.remote.workspace.is_none() && app.remote.opening_outstanding();
            if let Some(terminal) = app.terminal_pane_mut() {
                terminal.set_opening_host(opening);
            }
        }
        hits.push(rect, Hit::Pane(id));
        // The panes of the main area as tabs in the header.
        let stack = app.ws.active_tab().layout.stack_of(id);
        let closable = app.can_close(id);
        let tabs: Vec<(PaneId, String)> = if closable || stack.len() > 1 {
            stack
                .iter()
                .filter_map(|p| app.panes.get(p).map(|pane| (*p, pane.title())))
                .collect()
        } else {
            Vec::new()
        };
        let workspace_key = app
            .panes
            .get(&id)
            .filter(|p| p.shows_welcome())
            .map(|_| app.chord_of("workspace.pick"));
        if let Some(pane) = app.panes.get_mut(&id) {
            if let Some(key) = workspace_key {
                if let Some(editor) = (pane.as_mut() as &mut dyn std::any::Any)
                    .downcast_mut::<robotou_editor::EditorPane>()
                {
                    editor.set_workspace_key(key);
                }
            }
            let (pane_controls, bars) = draw_pane(
                frame,
                rect,
                r.body,
                pane.as_mut(),
                (id, &tabs),
                application_focused && id == focused,
            );
            controls.extend(pane_controls);
            app.scrollbars_drawn
                .extend(bars.into_iter().map(|bar| (id, bar)));
        }
        // The terminal's cursor is where the focused pane is typed into. A pane without the focus
        // shows none, and a popup takes the keys.
        let caret = robotou_core::caret::take(frame.buffer_mut(), rect);
        if let (Some(at), true, Mode::Normal) =
            (caret, application_focused && id == focused, &app.mode)
        {
            input_at = Some((at.x, at.y));
            frame.set_cursor_position(at);
        }
    }

    // The trailing padding belongs to the pane tab, never its close button.
    for (rect, hit) in &controls {
        if let Hit::StackTab(id) = hit {
            paint_notice_badge(frame.buffer_mut(), *rect, app.notices.unread_pane(*id));
        }
    }

    // The welcome page belongs to every visible empty editor, independently
    // of focus. Avoid leaving fragments around a modal or command palette.
    if app.modal.is_none() && matches!(app.mode, Mode::Normal) {
        for (id, rect) in &rects {
            if !app.panes.get(id).is_some_and(|p| p.shows_welcome()) {
                continue;
            }
            let area = chrome(*rect, r.body).inner;
            let height = robotou_core::branding::CARROT_ART.len() as u16;
            let (x, y) = if area.width >= 29 && area.height >= height {
                (area.x + 32.min(area.width - 9), area.y)
            } else if area.width >= 9 && area.height >= height + 16 {
                (area.x, area.bottom() - height)
            } else {
                continue;
            };
            frame.render_widget(
                Paragraph::new(robotou_core::branding::carrot_lines()),
                Rect::new(x, y, 9, height),
            );
        }
    }
    let mut words = Vec::new();
    let (bar, strip) = render_tab_bar(frame, r.tabs, app, title);
    for (rect, hit) in bar {
        if let Hit::Menu(index) = hit {
            words.resize(crate::menubar::MENUS.len(), 0);
            words[index] = rect.x;
        }
        hits.push(rect, hit);
    }
    app.menu_words = words;
    app.desk.render_strip(frame, strip);
    // Dividers win over the borders they cover, and what is in a header over the divider that the
    // rest of its row is.
    for (id, boundary, _) in app.dividers(area) {
        hits.push(boundary, Hit::Divider(id));
    }
    for (rect, hit) in controls {
        hits.push(rect, hit);
    }
    if let Some(at) = render_modal(frame, app, &mut hits) {
        if matches!(app.mode, Mode::Normal) {
            frame.set_cursor_position(at);
        }
    }
    app.hitmap = hits;

    app.status_targets = crate::statusbar::render(frame, r.status, app);
    app.hint_targets = render_hint(frame, r.hint, app);
    crate::notices::render(frame, r.body, app, input_at);
    let (palette_area, palette_targets, palette_scrollbar) = match &app.mode {
        Mode::Palette(state) => crate::palette_view::render(frame, area, state),
        _ => (Rect::default(), Vec::new(), None),
    };
    app.palette_targets = (palette_area, palette_targets);
    app.palette_scrollbar = palette_scrollbar;
    app.overlay_scrollbar = match &app.mode {
        Mode::HostPicker(state) => render_host_picker(frame, area, state),
        Mode::Ports(state) => render_ports(frame, area, app, state),
        Mode::Lsp(state) => render_popup(
            frame,
            area,
            "Manage language servers",
            &state.header(),
            &state.rows(),
            state.selected,
        ),
        Mode::HostSessions(state) => render_popup(
            frame,
            area,
            state.title(),
            &state.header(),
            &state.rows(),
            state.selected,
        ),
        Mode::Devices(state) => render_popup(
            frame,
            area,
            "Telnet / Serial",
            &state.header(),
            &state.rows(),
            state.selected,
        ),
        Mode::SessionLabel(editor) => {
            editor.render(frame, area);
            None
        }
        Mode::Quark(state) if state.editing() => {
            if let Mode::Quark(state) = &mut app.mode {
                state.draw_document(frame, area);
            }
            None
        }
        Mode::Quark(state) if state.draw_login_qr(frame, area) => None,
        Mode::Quark(state) => {
            let bar = render_popup(
                frame,
                area,
                &app.quark_drive_title(),
                &state.header(),
                &state.rows(),
                state.cursor(),
            );
            for (rect, label, _) in state.toolbar(popup_area(area)) {
                frame.render_widget(
                    Paragraph::new(label).style(robotou_core::theme::header_style(true)),
                    rect,
                );
            }
            bar
        }
        Mode::Usb(state) => render_popup(
            frame,
            area,
            if state.sharing_active() || state.details {
                "USB sharing"
            } else {
                "Local USB devices"
            },
            &state.query,
            &state.rows(),
            state.cursor(),
        ),
        Mode::Workspaces(state) => state.render(frame, area),
        Mode::Context(menu) => {
            crate::context_menu::render(frame, area, menu);
            None
        }
        Mode::Password(state) => {
            render_password(frame, area, state);
            None
        }
        Mode::HostKey(state) => {
            let rows = state.rows();
            render_popup(frame, area, " New host ", &state.text, &rows, rows.len());
            None
        }
        Mode::Confirm(state) => {
            crate::confirm::render(frame, area, state);
            None
        }
        Mode::TransferConfirm(state) => {
            crate::transfer_confirm::render(frame, area, state);
            None
        }
        Mode::SyncCenter(center) => {
            center.render(frame, area, &app.sync_view);
            None
        }
        Mode::Jobs(state) => {
            crate::jobs::render(frame, area, app, state);
            None
        }
        #[cfg(target_os = "linux")]
        Mode::Connections(center) => {
            center.render(frame, area, app);
            None
        }
        Mode::Metrics(state) => {
            crate::host_metrics::render_card(frame, area, app, state);
            None
        }
        _ => None,
    };
    crate::tooltip::render(frame, area, app);
    robotou_core::scrollbar::set_enabled(true);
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

/// Which of a header's tabs are drawn, when they are `widths` wide with a cell between two and
/// there are `room` cells: as many as fit, the tab at `shown` always among them. `‹` and `›` take a
/// cell each where tabs are left out.
fn tabs_shown(widths: &[usize], shown: usize, room: usize) -> std::ops::Range<usize> {
    let fits = |range: &std::ops::Range<usize>| {
        let arrows = usize::from(range.start > 0) + usize::from(range.end < widths.len());
        let tabs = &widths[range.clone()];
        tabs.iter().sum::<usize>() + tabs.len().saturating_sub(1) + arrows <= room
    };
    let mut range = shown..shown + 1;
    loop {
        let before = (range.start > 0).then(|| range.start - 1..range.end);
        let after = (range.end < widths.len()).then(|| range.start..range.end + 1);
        match [before, after].into_iter().flatten().find(fits) {
            Some(wider) => range = wider,
            None => return range,
        }
    }
}

/// Draws a pane with its header: its title, or for a pane of the main area (`stack`: the pane shown
/// and the title of every pane of its stack, in tab order) one tab per pane with a `×`, and its
/// toolbar at the right when there is room. Returns where each tab and button is.
fn draw_pane(
    frame: &mut Frame,
    rect: Rect,
    body: Rect,
    pane: &mut dyn Pane,
    stack: (PaneId, &[(PaneId, String)]),
    focused: bool,
) -> (Vec<(Rect, Hit)>, Vec<robotou_core::ScrollbarRegion>) {
    let parts = chrome(rect, body);
    let tools = pane.toolbar();
    // The header's cells before the corner, which nothing in the row may cover.
    let cells = usize::from(
        parts
            .header
            .width
            .saturating_sub(u16::from(parts.border.is_some())),
    );
    let mut tab_hits: Vec<(Rect, Hit)> = Vec::new();
    let line_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let title_style = robotou_core::theme::header_style(focused);
    let buf = frame.buffer_mut();
    if parts.header.height > 0 {
        let (shown, tabs) = stack;
        let mut spans = Vec::new();
        let mut used: u16 = 0;
        if tabs.is_empty() {
            let title = pane.title();
            let label = format!(
                " {} ",
                robotou_core::cells::cut(&title, cells.saturating_sub(2))
            );
            used = label.width() as u16;
            spans.push(Span::styled(label, title_style));
        } else {
            let other = robotou_core::theme::header_style(false);
            // A title too long for the row is cut, so that its `×` is there.
            let most = cells.saturating_sub(2 + 5).max(1);
            let titles: Vec<String> = tabs
                .iter()
                .map(|(_, title)| format!(" {} ", robotou_core::cells::cut(title, most)))
                .collect();
            let close = "× ";
            let widths: Vec<usize> = titles.iter().map(|t| t.width() + close.width()).collect();
            let at = tabs.iter().position(|(id, _)| *id == shown).unwrap_or(0);
            let range = tabs_shown(&widths, at, cells);
            let mut put = |text: &str, style: Style, hit: Option<Hit>| {
                let width = text.width() as u16;
                if let Some(hit) = hit {
                    let x = parts.header.x + used;
                    tab_hits.push((Rect::new(x, parts.header.y, width, 1), hit));
                }
                spans.push(Span::styled(text.to_string(), style));
                used += width;
            };
            if range.start > 0 {
                put("‹", other, Some(Hit::StackTab(tabs[range.start - 1].0)));
            }
            for i in range.clone() {
                if i > range.start {
                    put("│", line_style, None);
                }
                let id = tabs[i].0;
                let style = if id == shown { title_style } else { other };
                put(&titles[i], style, Some(Hit::StackTab(id)));
                put(close, style, Some(Hit::StackClose(id)));
            }
            if range.end < tabs.len() {
                put("›", other, Some(Hit::StackTab(tabs[range.end].0)));
            }
        }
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
        // The toolbar, right-aligned, when it fits with a piece of rule before it.
        let labels: Vec<String> = tools.iter().map(|t| format!(" {} ", t.label)).collect();
        let width: usize = labels.iter().map(|l| l.width()).sum();
        let room = !tools.is_empty() && width + 2 <= rule;
        if room {
            rule -= width;
        }
        spans.push(Span::styled("─".repeat(rule), line_style));
        if room {
            let mut x = parts.header.x + used + rule as u16;
            for (i, (tool, label)) in tools.iter().zip(labels).enumerate() {
                let w = label.width() as u16;
                tab_hits.push((Rect::new(x, parts.header.y, w, 1), Hit::Tool(stack.0, i)));
                x += w;
                let style = if tool.enabled {
                    Style::default().fg(Color::White)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                spans.push(Span::styled(label, style));
            }
        }
        // In a header too narrow for its tab, neither the row nor its clicks reach the corner.
        let row = Rect {
            width: cells as u16,
            ..parts.header
        };
        Paragraph::new(Line::from(spans)).render(row, buf);
        for (rect, _) in &mut tab_hits {
            *rect = rect.intersection(row);
        }
        tab_hits.retain(|(rect, _)| rect.width > 0);
        if let Some(corner) = corner {
            if let Some(cell) = buf.cell_mut((row.right(), row.y)) {
                cell.set_symbol(corner).set_style(line_style);
            }
        }
    }
    if let Some(border) = parts.border {
        for y in border.top()..border.bottom() {
            if let Some(cell) = buf.cell_mut((border.x, y)) {
                cell.set_symbol("│").set_style(line_style);
            }
        }
    }
    let mut scrollbars = Vec::new();
    pane.render(parts.inner, buf, focused, &mut scrollbars);
    (tab_hits, scrollbars)
}

/// Adds one label followed by a space at column `x` of row `y`; a click on either gets `hit`.
/// Returns the column after them.
fn push_label(
    spans: &mut Vec<Span<'_>>,
    hits: &mut Vec<(Rect, Hit)>,
    x: u16,
    y: u16,
    text: String,
    style: Style,
    hit: Option<Hit>,
) -> u16 {
    let width = text.width() as u16 + 1;
    hits.extend(hit.map(|hit| (Rect::new(x, y, width, 1), hit)));
    spans.push(Span::styled(text, style));
    spans.push(Span::raw(" "));
    x.saturating_add(width)
}

/// A label of the top row: its text, how it looks and what a click on it gets.
type Label = (String, Style, Option<Hit>);

fn launcher_style(open: bool, enabled: bool) -> Style {
    if open {
        robotou_core::theme::header_style(true)
    } else if enabled {
        Style::default().fg(Color::White)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

/// Prefer the main view to the panel, without summing mirrored views.
fn launcher_count(
    app: &App,
    addon: &str,
    launcher: &robotou_addon_api::LauncherDescriptor,
) -> String {
    let mut count = None;
    for pane in app.panes.values() {
        if let robotou_core::PaneKind::Addon { addon: id, view } =
            crate::addons::canonical_kind(pane.kind())
        {
            if id.as_str() != addon {
                continue;
            }
            if view == launcher.layout.main {
                count = pane.launcher_badge();
                break;
            }
            if view == launcher.layout.panel {
                count = pane.launcher_badge();
            }
        }
    }
    match count {
        Some(n @ 1..=99) => format!(" {n}"),
        Some(100..) => " 99+".into(),
        _ => String::new(),
    }
}

/// A launcher's symbol with its count, for a row too narrow for its name.
fn launcher_symbol(app: &App, hit: &Hit) -> Option<String> {
    match hit {
        Hit::Launcher(name) => {
            crate::app::Launcher::from_label(name).map(|launcher| launcher.symbol().to_string())
        }
        Hit::AddonLauncher { addon, launcher } => {
            let icon = crate::addons::descriptors()
                .into_iter()
                .find(|descriptor| descriptor.id.as_str() == addon)
                .filter(|descriptor| {
                    descriptor
                        .launchers
                        .iter()
                        .any(|item| item.id.as_str() == launcher)
                })
                .map(|descriptor| descriptor.icon)?;
            let count = crate::addons::launcher(addon, launcher)
                .filter(|_| crate::addons::is_enabled(addon))
                .map(|l| launcher_count(app, addon, &l))
                .unwrap_or_default();
            Some(format!("{icon}{count}"))
        }
        _ => None,
    }
}

fn show_launcher(id: &str, enabled: bool) -> bool {
    if id == "todo" && crate::addons::is_enabled("calendar") {
        return false;
    }
    enabled || !matches!(id, "todo" | "calendar" | "memo" | "contacts")
}

pub(crate) const NOTICE_BG: Color = Color::Rgb(198, 48, 74);

/// Use only existing padding. This also keeps the hit map stable when a badge changes.
fn paint_notice_badge(buf: &mut ratatui::buffer::Buffer, rect: Rect, count: usize) {
    if count == 0
        || rect.width < 2
        || rect.height == 0
        || !buf.area.contains((rect.right() - 1, rect.y).into())
    {
        return;
    }
    let room = (rect.x + 1..rect.right())
        .rev()
        .take(3)
        .take_while(|&x| {
            buf[(x, rect.y)].symbol() == " " && buf[(x - 1, rect.y)].symbol().width() <= 1
        })
        .count();
    if room == 0 {
        return;
    }
    let mut label = if count > 99 {
        "99+".to_owned()
    } else {
        count.to_string()
    };
    if label.len() > room {
        label = "•".to_owned();
    }
    let x = rect.right() - label.width() as u16;
    buf.set_string(
        x,
        rect.y,
        label,
        Style::default()
            .fg(Color::White)
            .bg(NOTICE_BG)
            .add_modifier(Modifier::BOLD),
    );
}

/// Draws the tab bar and returns the rectangle of every tab label and dock toggle, and where the
/// launcher row leaves the open sessions to the desk (empty on short screens).
fn render_tab_bar(
    frame: &mut Frame,
    mut area: Rect,
    app: &App,
    title: Option<&mut WindowTitle<'_>>,
) -> (Vec<(Rect, Hit)>, Rect) {
    let full = area;
    let mut reserve = 0;
    if let Some(title) = &title {
        area.width = area.width.saturating_sub(title.buttons);
        reserve = (area.width / 6)
            .clamp(6, 20)
            .min(area.width.saturating_sub(9));
        area.width -= reserve;
    }
    let mut tabs = Vec::new();
    if area.width >= crate::menubar::WORDS_FROM {
        for index in crate::menubar::ORDER {
            let word = crate::menubar::MENUS[index].0;
            let lead = if index == 0 { " " } else { "" };
            tabs.push((
                format!("{lead}{}", tr(word)),
                Style::default().add_modifier(Modifier::BOLD),
                Some(Hit::Menu(index)),
            ));
        }
        if title.is_none() {
            tabs.push(("│".to_string(), Style::default().fg(Color::DarkGray), None));
        }
    } else {
        tabs.push((
            if area.width < 3 { "≡" } else { " ≡ " }.to_string(),
            Style::default().add_modifier(Modifier::BOLD),
            Some(Hit::MainMenu),
        ));
    }
    // Built-ins and registered add-ons share the same launcher row.
    let first_launcher = tabs.len();
    for descriptor in crate::addons::descriptors() {
        for launcher in descriptor.launchers {
            let enabled = crate::addons::is_enabled(descriptor.id.as_str());
            // Optional planners are discoverable through the menu, slash commands
            // and Settings without using space on the title bar until opted in.
            if !show_launcher(descriptor.id.as_str(), enabled) {
                continue;
            }
            let open = app.addon_launcher_open(descriptor.id.as_str(), launcher.id.as_str())
                || (descriptor.id.as_str() == "calendar"
                    && app.addon_launcher_open("todo", "todo"));
            let count = if enabled {
                launcher_count(app, descriptor.id.as_str(), &launcher)
            } else {
                String::new()
            };
            tabs.push((
                format!(" {} {}{count} ", descriptor.icon, tr(launcher.title)),
                launcher_style(open, enabled),
                Some(Hit::AddonLauncher {
                    addon: descriptor.id.to_string(),
                    launcher: launcher.id.to_string(),
                }),
            ));
        }
    }
    use crate::app::Launcher;
    let builtin = |launcher: Launcher| {
        (
            format!(" {} {} ", launcher.symbol(), tr(launcher.word())),
            launcher_style(app.launcher_open(launcher), true),
            Some(Hit::Launcher(launcher.label())),
        )
    };
    tabs.push(builtin(Launcher::Db));
    tabs[first_launcher..].sort_by_key(|(_, _, hit)| {
        let label = match hit {
            Some(Hit::Launcher(name)) => *name,
            Some(Hit::AddonLauncher { launcher, .. }) => launcher.as_str(),
            _ => return usize::MAX,
        };
        app.launcher_order
            .iter()
            .position(|id| id == label)
            .unwrap_or_else(|| {
                app.launcher_order.len()
                    + Launcher::ALL
                        .iter()
                        .position(|entry| entry.label() == label)
                        .unwrap_or(Launcher::ALL.len())
            })
    });
    let mut hits = Vec::new();
    let split = area.height > 1;
    let strip = if split {
        let launchers = tabs.drain(first_launcher..).collect();
        launcher_row(frame, full, app, launchers, &mut hits)
    } else {
        Rect::default()
    };
    // The tab strip only when there is more than the code tab to choose from.
    let visible = app.ws.visible_indices();
    if visible.len() > 1 {
        tabs.push(("│".to_string(), Style::default().fg(Color::DarkGray), None));
        for index in visible {
            let number = app.ws.tab_number(index).unwrap_or(0);
            let name = &app.ws.tabs[index].name;
            let style = robotou_core::theme::header_style(index == app.ws.active);
            tabs.push((format!(" {number} {name} "), style, Some(Hit::Tab(index))));
        }
    }

    let tab = app.ws.active_tab();
    let mut docks = Vec::new();
    // DB and Mail are launchers now, not panels.
    for kind in DockKind::ALL {
        let style = if kind.visible(tab) {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        docks.push((
            if robotou_core::graphics::cell_size().is_some() && full.width >= 120 {
                format!(
                    " ◇ {} ",
                    match kind.label() {
                        "files" => robotou_core::t!("Files"),
                        "git" => "Git".into(),
                        "term" => robotou_core::t!("Terminal"),
                        "agent" => robotou_core::t!("Agent"),
                        other => other.into(),
                    }
                )
            } else {
                format!(" {} ", kind.label())
            },
            style,
            Some(Hit::DockToggle(kind.label())),
        ));
    }

    #[cfg(feature = "desktop")]
    if robotou_core::graphics::cell_size().is_some() && full.width >= 120 {
        docks.push((
            format!(" {} ", tr("Background")),
            Style::default().fg(Color::Rgb(194, 172, 255)),
            Some(Hit::Launcher("background")),
        ));
    }
    // Keep Settings at the far edge after all optional launchers and panel toggles.
    docks.push(builtin(Launcher::Settings));
    let width_of = |tabs: &[Label], docks: &[Label]| -> usize {
        tabs.iter()
            .chain(docks)
            .map(|(text, _, _)| text.width() + 1)
            .sum()
    };
    // Keep the launcher names readable beside Sessions. Labels already have a gap.
    if area.width >= crate::menubar::WORDS_FROM && width_of(&tabs, &docks) > area.width as usize {
        for (label, _, hit) in &mut tabs[first_launcher..] {
            if matches!(hit, Some(Hit::Launcher(_) | Hit::AddonLauncher { .. })) {
                *label = label.trim().to_owned();
            }
        }
        for (label, _, _) in &mut docks {
            *label = label.trim().to_owned();
        }
    }
    // Too wide: the tabs other than the active one shrink to their numbers, from the right,
    // one at a time until the row fits.
    for at in (0..tabs.len()).rev() {
        if width_of(&tabs, &docks) <= area.width as usize {
            break;
        }
        if let Some(Hit::Tab(index)) = tabs[at].2 {
            if index != app.ws.active {
                let number = app.ws.tab_number(index).unwrap_or(0);
                tabs[at].0 = format!(" {number} ");
            }
        }
    }
    // Then a long name of the active tab gives way, before the buttons beside it do.
    let over = width_of(&tabs, &docks).saturating_sub(area.width as usize);
    if over > 0 {
        if let Some((label, _, _)) = tabs
            .iter_mut()
            .find(|tab| matches!(tab.2, Some(Hit::Tab(index)) if index == app.ws.active))
        {
            let width = label.width();
            let room = width.saturating_sub(over).max(width.min(14));
            *label = format!(
                " {} ",
                robotou_core::cells::cut(label.trim(), room.saturating_sub(2))
            );
        }
    }
    if width_of(&tabs, &docks) > area.width as usize {
        docks.last_mut().unwrap().0 = format!(" {} ", Launcher::Settings.symbol());
    }
    // Still too wide: the launchers keep only their symbols, from the right (their tooltips name
    // them).
    for at in (0..tabs.len()).rev() {
        if width_of(&tabs, &docks) <= area.width as usize {
            break;
        }
        let symbol = tabs[at]
            .2
            .as_ref()
            .and_then(|hit| launcher_symbol(app, hit));
        if let Some(symbol) = symbol {
            tabs[at].0 = format!(" {symbol} ");
        }
    }
    // Prefer the desktop's own panel icons over a row of single letters.
    for at in (0..docks.len() - 1).rev() {
        if width_of(&tabs, &docks) <= area.width as usize {
            break;
        }
        if title.is_some() && matches!(docks[at].2, Some(Hit::DockToggle(_))) {
            docks[at].0 = " ◇ ".into();
            continue;
        }
        let first: String = docks[at]
            .0
            .trim()
            .trim_start_matches("◇ ")
            .chars()
            .take(1)
            .collect();
        docks[at].0 = format!(" {first} ");
    }
    while docks.len() > 1 && width_of(&tabs, &docks) > area.width as usize {
        docks.remove(docks.len() - 2);
    }
    // The active tab is the last one to go.
    while tabs.len() > first_launcher && width_of(&tabs, &docks) > area.width as usize {
        let at = (first_launcher..tabs.len())
            .rev()
            .find(|&at| !matches!(tabs[at].2, Some(Hit::Tab(index)) if index == app.ws.active))
            .unwrap_or(first_launcher);
        tabs.remove(at);
    }
    // Not even the menu and Settings fit: the menu alone, never under the window's buttons.
    if width_of(&tabs, &docks) > area.width as usize {
        docks.clear();
    }
    let used = width_of(&tabs, &docks);
    let mut pad = (area.width as usize).saturating_sub(used);

    // The first row ends where the window's own buttons start.
    let row = Rect::new(full.x, full.y, area.width + reserve, full.height.min(1));
    let mut spans = Vec::new();
    let mut x = area.x;
    let mut title = title;
    let mut tabs = tabs.into_iter();
    for (text, style, hit) in tabs.by_ref().take(first_launcher) {
        x = push_label(&mut spans, &mut hits, x, area.y, text, style, hit);
    }
    if let Some(title) = &mut title {
        // Leave the same gap in the drawn row and in the pointer hit map.
        x = x.min(row.right());
        let width = (reserve + pad as u16).min(row.right() - x);
        title.drag = x..x + width;
        spans.push(Span::raw(" ".repeat(width as usize)));
        x += width;
        pad = 0;
    }
    for (text, style, hit) in tabs {
        x = push_label(&mut spans, &mut hits, x, area.y, text, style, hit);
    }
    if (title.is_some() || robotou_core::graphics::cell_size().is_some())
        && !split
        && x > area.x
        && matches!(
            hits.last(),
            Some((
                _,
                Hit::Launcher(_) | Hit::AddonLauncher { .. } | Hit::Tab(_)
            ))
        )
    {
        if let Some(gap) = spans.last_mut() {
            *gap = Span::styled("│", Style::default().fg(Color::Rgb(101, 129, 152)));
        }
        if let Some((rect, _)) = hits.last_mut() {
            rect.width = rect.width.saturating_sub(1);
        }
    }
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    x = x.saturating_add(pad as u16);
    for (text, style, hit) in docks {
        x = push_label(&mut spans, &mut hits, x, area.y, text, style, hit);
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), row);
    // A click counts only where its label is drawn.
    for (rect, _) in &mut hits {
        *rect = rect.intersection(if rect.y == row.y { row } else { full });
    }
    hits.retain(|(rect, _)| rect.width > 0 && rect.height > 0);
    if let Some(title) = title {
        let name = Rect::new(title.drag.start, area.y, title.drag.len() as u16, 1);
        frame.render_widget(
            Paragraph::new(robotou_core::cells::cut(title.name, name.width as usize))
                .centered()
                .style(
                    Style::default()
                        .fg(Color::Rgb(195, 215, 233))
                        .add_modifier(Modifier::BOLD),
                ),
            name,
        );
    }
    if !app.notices.active.is_empty() {
        for (rect, hit) in &hits {
            let module = match hit {
                Hit::Launcher("db") => "Database",
                Hit::Launcher("settings") => "Settings",
                Hit::AddonLauncher { addon, launcher } => {
                    let Some(alias) = App::host_addon_launcher(addon, launcher) else {
                        continue;
                    };
                    alias.word()
                }
                Hit::DockToggle(name) => {
                    let Some(kind) = DockKind::ALL.into_iter().find(|k| k.label() == *name) else {
                        continue;
                    };
                    crate::notices::pane_module(&kind.pane_kind())
                }
                _ => continue,
            };
            let mut count = app.notices.unread_for(module);
            if module == "Calendar" && crate::addons::is_enabled("todo") {
                count += app.notices.unread_for("Todo");
            }
            paint_notice_badge(frame.buffer_mut(), *rect, count);
        }
    }
    (hits, strip)
}

/// The second row of a tall screen: the session manager, the open sessions (the desk draws them
/// in the area returned) and the launchers at the right. To keep the active session whole the
/// launchers keep only their symbols, then the button its own, then launchers that still do not
/// fit go behind `…` (the main menu).
fn launcher_row(
    frame: &mut Frame,
    full: Rect,
    app: &App,
    launchers: Vec<Label>,
    hits: &mut Vec<(Rect, Hit)>,
) -> Rect {
    let y = full.y + 1;
    let need = usize::from(app.desk.strip_need());
    let mut launchers = launchers;
    let width_of =
        |labels: &[Label]| -> usize { labels.iter().map(|(text, _, _)| text.width() + 1).sum() };
    // Each label has a space after it; `│ ` follows the button and precedes the launchers, and
    // a gap follows the sessions.
    let fixed = |button: &str| button.width() + 1 + 2 + need + 1 + 2;
    let mut wide = format!(" ≡ {} ", tr("Session manager"));
    if app.sessions.unseen > 0 {
        wide.push_str(&format!("•{} ", app.sessions.unseen));
    }
    let narrow = " ≡ ".to_owned();
    let available = usize::from(full.width);
    let room = available.saturating_sub(fixed(&narrow));
    // Keep the active session intact. Trim padding before hiding names and
    // retain unread counts even when the row only has room for icons.
    if width_of(&launchers) > room {
        for (text, _, _) in &mut launchers {
            *text = text.trim().to_owned();
        }
    }
    if width_of(&launchers) > room {
        for (text, _, hit) in &mut launchers {
            if let Some(icon) = hit.as_ref().and_then(|hit| launcher_symbol(app, hit)) {
                *text = icon;
            }
        }
        if width_of(&launchers) + 2 * launchers.len() <= room {
            for (text, _, _) in &mut launchers {
                *text = format!(" {text} ");
            }
        }
    }
    let button = if fixed(&wide) + width_of(&launchers) <= available {
        wide
    } else {
        narrow
    };
    let open = app.launcher_open(crate::app::Launcher::Sessions);
    let style = if open {
        robotou_core::theme::header_style(true)
    } else {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    };
    let rule = Style::default().fg(Color::DarkGray);
    let mut spans = Vec::new();
    let hit = Some(Hit::Launcher("sessions"));
    let mut x = push_label(&mut spans, hits, full.x, y, button, style, hit);
    if full.width >= 16 {
        x = push_label(&mut spans, hits, x, y, "│".into(), rule, None);
    }
    let start = x;
    let room = usize::from(full.right()).saturating_sub(usize::from(start) + need + 1 + 2);
    let count = launchers.len();
    let (mut right, mut used) = (Vec::new(), 0);
    for (i, (text, style, hit)) in launchers.into_iter().enumerate() {
        // Keep access to the full menu when even the symbols overflow.
        let more = if i + 1 < count { 2 } else { 0 };
        if used + text.width() + 1 + more > room {
            if used + 2 <= room {
                right.push(("…".to_owned(), style, Some(Hit::MainMenu)));
                used += 2;
            }
            break;
        }
        used += text.width() + 1;
        right.push((text, style, hit));
    }
    let sep = if right.is_empty() { 0 } else { 2 };
    let end = full.right().saturating_sub(used as u16 + sep);
    spans.push(Span::raw(" ".repeat(usize::from(end.saturating_sub(x)))));
    x = x.max(end);
    if sep > 0 {
        x = push_label(&mut spans, hits, x, y, "│".into(), rule, None);
    }
    for (text, style, hit) in right {
        x = push_label(&mut spans, hits, x, y, text, style, hit);
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::Rgb(25, 35, 50))),
        Rect::new(full.x, y, full.width, 1),
    );
    Rect::new(start, y, end.saturating_sub(start + 1), 1)
}

/// The input row while no input layer is open: what keys do now. The mode is on the status bar.
fn render_hint(frame: &mut Frame, area: Rect, app: &App) -> Vec<(Rect, HintAction)> {
    let (spans, targets) = hintbar::spans(app, area, 0);
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
    targets
}

fn render_ports(
    frame: &mut Frame,
    screen: Rect,
    app: &App,
    state: &crate::ports::PortsState,
) -> Option<robotou_core::Scrollbar> {
    if let Some(choosing) = &state.choosing {
        return render_popup(
            frame,
            screen,
            &choosing.title(),
            &choosing.text,
            &choosing.rows(),
            choosing.selected(),
        );
    }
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
    )
}

fn render_host_picker(
    frame: &mut Frame,
    screen: Rect,
    state: &HostPickerState,
) -> Option<robotou_core::Scrollbar> {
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
    )
}

fn render_password(frame: &mut Frame, screen: Rect, state: &crate::ssh_password::PasswordState) {
    let rows = state.rows();
    // No row is chosen: they only say what is asked.
    render_popup(
        frame,
        screen,
        state.title(),
        &state.shown(),
        &rows,
        rows.len(),
    );
}

/// Short screens need the entire height for list rows and their pointer targets.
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
) -> Option<robotou_core::Scrollbar> {
    let area = popup_area(screen);
    frame.render_widget(Clear, area);
    let title = robotou_core::cells::cut(tr(title.trim()), area.width.saturating_sub(4) as usize);
    let block = robotou_core::theme::window_block().title(format!(" {title} "));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible = inner.height.saturating_sub(1) as usize;
    let first = popup_first(selected, visible);
    let list_area = Rect::new(
        inner.x,
        inner.y.saturating_add(1),
        inner.width,
        visible as u16,
    );
    let bar = robotou_core::Scrollbar::new(
        list_area,
        robotou_core::ScrollPosition::new(rows.len(), visible, first),
    );
    let content = robotou_core::scrollbar::content_area(inner, rows.len() > visible);

    let room = usize::from(content.width.saturating_sub(3));
    let skip = query
        .char_indices()
        .map(|(i, _)| i)
        .chain([query.len()])
        .find(|i| query[*i..].width() <= room)
        .unwrap_or(query.len());
    let shown = format!("> {}", &query[skip..]);
    frame.set_cursor_position((content.x + shown.width() as u16, content.y));
    let mut lines = vec![Line::from(shown)];
    for (i, text) in rows.iter().enumerate().skip(first).take(visible) {
        let style = if i == selected {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        let text = robotou_core::cells::cut(text, content.width as usize);
        lines.push(Line::styled(text, style));
    }
    frame.render_widget(Paragraph::new(lines), content);
    if let Some(scrollbar) = bar {
        let (track, thumb) = robotou_core::theme::scrollbar_styles(true);
        scrollbar.draw(frame.buffer_mut(), track, thumb);
    }
    bar
}

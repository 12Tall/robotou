//! The review shows the entire selection in marking order, including filtered-out paths.
use super::*;
use ratatui::crossterm::event::{KeyCode as K, KeyEvent, KeyModifiers as M};

pub(super) fn toggle(area: Rect) -> Rect {
    let width = tr(" F6 Review ").width() as u16;
    if area.height < 4 || area.width < width + 2 {
        return Rect::default();
    }
    Rect::new(area.x + 1, area.y + 2, width, 1)
}

pub(crate) fn buttons(area: Rect) -> Vec<(Rect, &'static str, KeyEvent)> {
    let mut buttons = vec![];
    if area.height < 4 {
        return buttons;
    }
    let mut x = area.x + 1;
    for (label, key) in [
        (" Esc Back ", K::Esc.into()),
        (" Ctrl+Z Undo ", KeyEvent::new(K::Char('z'), M::CONTROL)),
        (" Enter Open selected ", K::Enter.into()),
        (" a Agent draft ", K::Char('a').into()),
    ] {
        let mut label = tr(label);
        if key.code == K::Char('a') && x + label.width() as u16 >= area.right() {
            label = " a Agent ";
        }
        let width = label.width() as u16;
        if x + width >= area.right() {
            continue;
        }
        buttons.push((Rect::new(x, area.y + 1, width, 1), label, key));
        x += width + 1;
    }
    buttons
}

pub(super) fn render(
    frame: &mut Frame,
    screen: Rect,
    state: &PaletteState,
    selected: usize,
) -> (Rect, Vec<(Rect, usize)>, Option<robotou_core::Scrollbar>) {
    let paths = state.marked_paths();
    let mut area = area(screen, paths.len().clamp(6, MAX_LINES), true);
    area.width = screen.width.min(112);
    area.x = screen.x + (screen.width - area.width) / 2;
    area.height = area
        .height
        .saturating_add(2)
        .min(crate::ui::regions(screen, true).body.height);
    frame.render_widget(Clear, area);
    let accent = Style::default().fg(Color::LightCyan);
    let muted = Style::default().fg(Color::Rgb(143, 166, 190));
    let edge = usize::from(area.width.saturating_sub(2));
    let title = format!("{}  ·  {}", tr("Selected files"), paths.len());
    let block = robotou_core::theme::window_block()
        .title(format!(" {} ", cut(&title, edge.saturating_sub(2))))
        .title_bottom(if let Some(error) = state.review_message() {
            Line::styled(
                format!(" {} ", cut(error, edge.saturating_sub(2))),
                Style::default().fg(Color::LightRed),
            )
        } else {
            Line::styled(
                footer(
                    &[("Del", tr("Remove from selection")), ("Esc", tr("Back"))],
                    &[1, 0],
                    edge,
                ),
                muted,
            )
        });
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut targets = vec![];
    if inner.width == 0 || inner.height < 2 {
        return (area, targets, None);
    }
    // Keep button positions fixed. A second click after Undo must never open the batch.
    for (rect, label, key) in buttons(area) {
        let disabled = (key.code == K::Char('z') && !state.can_undo_removal())
            || (matches!(key.code, K::Enter | K::Char('a')) && state.marked_len() == 0);
        let style = if disabled {
            Style::default().fg(Color::DarkGray)
        } else if key.code == K::Enter {
            Style::default().fg(Color::Black).bg(Color::LightCyan)
        } else {
            accent.bg(Color::Rgb(33, 50, 69))
        };
        frame.render_widget(Span::styled(label, style), rect);
    }
    if paths.is_empty() {
        frame.render_widget(
            Line::styled(tr("Selection empty · Ctrl+Z restores a file"), muted),
            Rect::new(inner.x, inner.y + 1, inner.width, 1),
        );
        return (area, targets, None);
    }
    let summary = u16::from(inner.height >= 4);
    let heading = u16::from(inner.height >= 5);
    let list = Rect::new(
        inner.x,
        inner.y + 1 + heading,
        inner.width,
        inner.height - 1 - summary - heading,
    );
    let shown = list.height as usize;
    let first = (selected + 1).saturating_sub(shown);
    let bar = robotou_core::Scrollbar::new(
        list,
        robotou_core::ScrollPosition::new(paths.len(), shown, first),
    );
    let content = robotou_core::scrollbar::content_area(list, bar.is_some());
    let width = usize::from(content.width);
    let names = if width >= 64 { width * 2 / 5 } else { 0 };
    if heading > 0 {
        let mut line = Line::styled(format!("  ×   {}", tr("File")), muted);
        if names > 0 {
            line.push_span(" ".repeat(names.saturating_sub(line.width())));
            line.push_span(Span::styled(tr("Folder"), muted));
        }
        frame.render_widget(line, Rect::new(inner.x, inner.y + 1, inner.width, 1));
    }
    for (i, path) in paths.iter().enumerate().skip(first).take(shown) {
        let row = Rect::new(content.x, content.y + (i - first) as u16, content.width, 1);
        let style = if i == selected {
            accent.bg(Color::Rgb(34, 67, 83))
        } else {
            Style::default()
        };
        frame.buffer_mut().set_style(row, style);
        let mut line = Line::from(Span::styled("  ×   ", Style::default().fg(Color::LightRed)));
        if names == 0 {
            line.push_span(picker::abbreviate(path, width.saturating_sub(6)));
        } else {
            let (dir, file) = path
                .rsplit_once(['/', std::path::MAIN_SEPARATOR])
                .unwrap_or((".", path));
            line.push_span(picker::abbreviate(file, names - 7));
            line.push_span(" ".repeat(names.saturating_sub(line.width())));
            line.push_span(Span::styled(
                picker::abbreviate(if dir.is_empty() { "/" } else { dir }, width - names),
                muted,
            ));
        }
        frame.render_widget(line, row);
        targets.push((row, i));
    }
    if summary > 0 {
        let prefix = format!(" {}/{}  ", selected + 1, paths.len());
        let text = picker::abbreviate(
            &paths[selected],
            usize::from(inner.width).saturating_sub(prefix.width()),
        );
        frame.render_widget(
            Line::from(vec![Span::styled(prefix, accent), Span::raw(text)]),
            Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
        );
    }
    if let Some(bar) = bar {
        let (track, thumb) = robotou_core::theme::scrollbar_styles(true);
        bar.draw(frame.buffer_mut(), track, thumb);
    }
    (area, targets, bar)
}

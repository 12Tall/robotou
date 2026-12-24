//! The host supplies a renderer only for a graphical reader. The lifetime of
//! the renderer, including any pending work, belongs to one opened message.
use super::*;
use graphics::{HtmlBody, HtmlFrame, HtmlLink};
use robotou_core::{graphics, scrollbar, ScrollPosition};

pub(super) struct TextLink {
    row: usize,
    columns: std::ops::Range<u16>,
    href: Arc<str>,
}

/// Keep the whole destination even when a URL spans several visual rows.
pub(super) fn mark_links(
    source: &str,
    rows: &mut [Line<'static>],
    base: usize,
    links: &mut Vec<TextLink>,
) {
    let mut targets = robotou_core::links::web_ranges(source)
        .map(|r| {
            let href: Arc<str> = Arc::from(&source[r.clone()]);
            (r, href)
        })
        .peekable();
    if targets.peek().is_none() {
        return;
    }
    let mut offset = 0;
    for (index, row) in rows.iter_mut().enumerate() {
        let raw = row.to_string();
        if !source[offset..].starts_with(&raw) {
            return;
        }
        let end = offset + raw.len();
        let mut spans = Vec::new();
        let mut tail = 0;
        while let Some((range, href)) = targets.peek() {
            if range.start >= end {
                break;
            }
            let start = range.start.saturating_sub(offset);
            let stop = range.end.min(end) - offset;
            if tail < start {
                spans.push(Span::raw(raw[tail..start].to_string()));
            }
            let label = &raw[start..stop];
            let x = raw[..start].width() as u16;
            links.push(TextLink {
                row: base + index,
                columns: x..x + label.width() as u16,
                href: Arc::clone(href),
            });
            spans.push(Span::styled(
                label.to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::UNDERLINED),
            ));
            tail = stop;
            if range.end > end {
                break;
            }
            targets.next();
        }
        if !spans.is_empty() {
            if tail < raw.len() {
                spans.push(Span::raw(raw[tail..].to_string()));
            }
            *row = Line::from(spans);
        }
        offset = end;
        if targets.peek().is_none() {
            break;
        }
    }
}

#[derive(Default)]
pub(super) struct Body {
    renderer: Option<Box<dyn HtmlBody>>,
    text: bool,
    failed: bool,
    first: usize,
    position: Option<ScrollPosition>,
    toggle: Option<Rect>,
    html_area: Rect,
    text_area: Option<(Rect, usize)>,
    pub(super) text_last: Option<usize>,
}

impl Body {
    pub(super) fn release(&mut self) {
        self.html_area = Rect::default();
        self.text_area = None;
        self.renderer = None;
        self.position = None;
        self.toggle = None;
        self.text_last = None;
    }

    pub(super) fn show_text(&mut self, area: Rect, first: usize) {
        self.text_area = Some((area, first));
    }

    pub(super) fn link(&mut self, at: Position, links: &[TextLink]) -> Option<HtmlLink> {
        if self.html_area.contains(at) {
            return self.renderer.as_ref()?.link_at(
                at.x - self.html_area.x,
                at.y - self.html_area.y,
                self.position?.first,
            );
        }
        let (area, first) = self.text_area?;
        if !area.contains(at) {
            return None;
        }
        let row = first + usize::from(at.y - area.y);
        let start = links.partition_point(|l| l.row < row);
        links[start..]
            .iter()
            .take_while(|l| l.row == row)
            .find(|l| l.columns.contains(&(at.x - area.x)))
            .map(|l| HtmlLink::Url(l.href.to_string()))
    }

    pub(super) fn tick(&mut self) -> bool {
        self.renderer.as_mut().is_some_and(|r| r.tick())
    }

    pub(super) fn action(&self) -> &'static str {
        if self.text || self.failed {
            "Show HTML"
        } else {
            "Show plain text"
        }
    }

    pub(super) fn toggle(&mut self) {
        self.text = !self.text && !self.failed;
        self.failed = false;
        self.release();
    }

    pub(super) fn set_first(&mut self, first: usize) -> bool {
        if let Some(pos) = self.position {
            self.first = first.min(pos.last());
            return true;
        }
        false
    }

    pub(super) fn scroll(&mut self, code: KeyCode) -> bool {
        let Some(pos) = self.position else {
            return false;
        };
        let line = graphics::cell_size().map_or(18, |(_, h)| usize::from(h));
        let page = pos.shown.saturating_sub(line).max(line);
        let first = match code {
            KeyCode::Home => 0,
            KeyCode::End => pos.last(),
            KeyCode::Up => self.first.saturating_sub(line),
            KeyCode::Down => self.first.saturating_add(line),
            KeyCode::PageUp => self.first.saturating_sub(page),
            KeyCode::Char(' ') | KeyCode::PageDown => self.first.saturating_add(page),
            _ => return false,
        };
        self.set_first(first)
    }

    pub(super) fn mouse(&mut self, event: MouseEvent, double: bool) -> bool {
        if event.kind == MouseEventKind::Down(MouseButton::Left)
            && self
                .toggle
                .is_some_and(|r| r.contains((event.column, event.row).into()))
        {
            if !double {
                self.toggle();
            }
            return true;
        }
        let code = match event.kind {
            MouseEventKind::ScrollUp => KeyCode::Up,
            MouseEventKind::ScrollDown => KeyCode::Down,
            _ => return false,
        };
        for _ in 0..WHEEL_STEP {
            if !self.scroll(code) {
                return false;
            }
        }
        true
    }

    fn frame(&mut self, area: Rect, raw: &[u8], generation: u64) -> HtmlFrame {
        if self.renderer.is_none() {
            self.renderer = graphics::body_renderer().and_then(|make| {
                robotou_mail::page::html_with_limit(raw, 16 * 1024 * 1024)
                    .map(|html| make(html, generation))
            });
        }
        self.renderer
            .as_mut()
            .map_or(HtmlFrame::Failed, |r| r.paint(area, self.first))
    }
}

impl Reading {
    pub(super) fn can_toggle_body(&self) -> bool {
        self.has_page
            && self.save.is_none()
            && graphics::cell_size().is_some()
            && graphics::body_renderer().is_some()
    }
}

pub(super) fn draw(
    reading: &mut Reading,
    top: &[Line<'static>],
    area: Rect,
    origin: (u16, u16),
    buf: &mut Buffer,
    focused: bool,
    scroll: &mut MailScrollRender<'_>,
) -> bool {
    if graphics::cell_size().is_none()
        || reading.save.is_some()
        || area.width < 18
        || usize::from(area.height) < top.len() + 5
    {
        reading.layout.inline.release();
        return false;
    }
    let width = usize::from(area.width);
    let bar = Style::default().bg(Color::Rgb(29, 45, 63));
    let pad = |s: &str| fit(s, width);
    let mut y = area.y;
    for line in top {
        buf.set_line(area.x, y, line, area.width);
        y += 1;
    }
    let can_toggle = reading.can_toggle_body();
    let layout = &mut reading.layout;
    layout.category_hit = None;
    let title = &reading.message.subject;
    buf.set_string(
        area.x,
        y,
        pad(title),
        bar.fg(Color::White).add_modifier(Modifier::BOLD),
    );
    y += 1;
    let sender = reading
        .message
        .from
        .iter()
        .map(message::Mailbox::shown)
        .collect::<Vec<_>>()
        .join(", ");
    let date = chrono::DateTime::parse_from_rfc2822(&reading.message.date)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default();
    let date_width = if date.width() + 22 <= width {
        date.width() + 1
    } else {
        0
    };
    buf.set_string(
        area.x,
        y,
        fit(&format!("{} {sender}", tr("From")), width - date_width),
        Style::default().fg(Color::Cyan),
    );
    if date_width > 0 {
        buf.set_string(
            area.right() - date_width as u16 + 1,
            y,
            date,
            Style::default().fg(Color::DarkGray),
        );
    }
    y += 1;
    for (item, category) in [(&layout.invitation, false), (&layout.category, true)] {
        if let Some(label) = item.as_ref().filter(|_| area.bottom() - y >= 5) {
            buf.set_string(area.x, y, pad(label), Style::default().fg(Color::Cyan));
            if category {
                layout.category_hit =
                    Some(Rect::new(area.x - origin.0, y - origin.1, area.width, 1));
            }
            y += 1;
        }
    }
    let toolbar = y;
    y += 1;
    let track = Rect::new(area.x, y, area.width, area.bottom() - y);
    let body = scrollbar::content_area(track, true);
    let view = &mut layout.inline;
    view.position = None;
    view.html_area = Rect::default();
    view.text_area = None;
    view.toggle = None;
    if can_toggle && !view.text && !view.failed {
        match view.frame(body, &reading.raw, scroll.generation) {
            HtmlFrame::Ready(pos) => {
                view.html_area = pane_local(body, origin);
                view.first = pos.first;
                view.position = Some(pos);
            }
            HtmlFrame::Loading => {}
            HtmlFrame::Failed => {
                view.release();
                view.failed = true;
            }
        }
    }
    let mut tools = Line::default();
    if can_toggle {
        let button = format!(" h {} ", tr(view.action()));
        view.toggle = Some(Rect::new(
            area.x - origin.0,
            toolbar - origin.1,
            button.width().min(width) as u16,
            1,
        ));
        tools.push_span(Span::styled(
            button,
            Style::default().fg(Color::Black).bg(Color::Cyan),
        ));
    }
    let note = if view.failed {
        tr("HTML unavailable · showing text")
    } else if view.position.is_some() {
        if robotou_core::graphics::mail_images().is_some() {
            tr("Remote HTTPS images enabled")
        } else {
            tr("Remote images blocked")
        }
    } else if view.renderer.is_some() {
        tr("Rendering rich preview…")
    } else {
        tr("Plain text")
    };
    let files = reading.message.attachments.len();
    if files > 0 {
        tools.push_span(Span::styled(
            format!("  {} {files}", tr("Attachments")),
            bar.fg(Color::Yellow),
        ));
    }
    tools.push_span(Span::styled(format!("  {note}"), bar.fg(Color::Gray)));
    buf.set_style(Rect::new(area.x, toolbar, area.width, 1), bar);
    buf.set_line(area.x, toolbar, &tools, area.width);
    let pos = if let Some(pos) = view.position {
        pos
    } else {
        // Text remains usable while the worker starts or if it is unavailable.
        // Keep long recipient and attachment lists in the scrollable region.
        let full_subject = title.width() > width;
        let full_sender = sender.width() + tr("From").width() + 1 > width - date_width;
        rebuild_reading_layout(reading, body.width, Some((full_subject, full_sender)));
        let layout = &mut reading.layout;
        let headers = layout.headers.iter();
        let total = headers.len() + 1 + layout.body.len();
        let pos = ScrollPosition::new(total, body.height.into(), reading.scroll);
        reading.scroll = pos.first;
        layout.shown = pos.shown;
        layout.inline.text_last = Some(pos.last());
        let skip = (headers.len() + 1)
            .saturating_sub(pos.first)
            .min(body.height.into()) as u16;
        layout.inline.show_text(
            pane_local(
                Rect::new(body.x, body.y + skip, body.width, body.height - skip),
                origin,
            ),
            pos.first.saturating_sub(headers.len() + 1),
        );
        let gap = Line::raw("");
        for (row, line) in headers
            .chain([&gap])
            .chain(layout.body.iter())
            .skip(pos.first)
            .take(pos.shown)
            .enumerate()
        {
            buf.set_line(body.x, body.y + row as u16, line, body.width);
        }
        pos
    };
    if let Some(region) = scrollbar::draw(
        track,
        pos,
        robotou_core::ScrollbarPart::MailRead,
        scroll.content_id,
        focused,
        buf,
    ) {
        scroll.scrollbars.push(region);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn html_links_use_the_visible_body_origin_and_painted_scroll_offset() {
        struct Fixture;
        impl HtmlBody for Fixture {
            fn paint(&mut self, _: Rect, _: usize) -> HtmlFrame {
                unreachable!()
            }
            fn tick(&mut self) -> bool {
                false
            }
            fn link_at(&self, x: u16, y: u16, top: usize) -> Option<HtmlLink> {
                (x == 3 && y == 1 && top == 120).then_some(HtmlLink::Anchor(250))
            }
        }
        let mut body = Body {
            html_area: Rect::new(8, 6, 60, 10),
            renderer: Some(Box::new(Fixture)),
            position: Some(ScrollPosition::new(600, 160, 120)),
            ..Default::default()
        };
        assert!(body.link(Position::new(11, 5), &[]).is_none());
        assert!(matches!(
            body.link(Position::new(11, 7), &[]),
            Some(HtmlLink::Anchor(250))
        ));
        body.release();
        assert!(body.link(Position::new(11, 7), &[]).is_none());
    }
    #[test]
    fn text_links_respect_wide_characters_and_scroll() {
        let mut links = Vec::new();
        let rows = wrap_body_links("first\n点此：https://example.test/x。", 60, &mut links);
        assert_eq!(rows[1].to_string(), "点此：https://example.test/x。");
        let mut body = Body::default();
        body.show_text(Rect::new(3, 2, 60, 1), 1);
        assert!(body.link(Position::new(8, 2), &links).is_none());
        assert!(
            matches!(body.link(Position::new(9,2),&links),Some(HtmlLink::Url(u)) if u=="https://example.test/x")
        );
        assert!(body.link(Position::new(31, 2), &links).is_none());
    }
}

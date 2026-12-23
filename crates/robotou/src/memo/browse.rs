//! Local, bounded preview. Never open a web view or send note content on selection.
use super::*;
use robotou_core::hitmap::contains;

#[derive(Default)]
pub(super) struct Layout {
    // Mouse events are relative to the pane, even when rendered in a modal.
    pub(super) list: Rect,
    preview: Rect,
}
impl Layout {
    pub(super) fn page(&self) -> isize {
        self.preview.height.saturating_sub(1).max(1) as isize
    }
}

impl Notebook {
    pub(super) fn load_preview(&mut self) {
        let key = self.rows.get(self.selected).map(|r| r.0);
        if matches!((&self.preview, key), (Some((old,_)), Some(k)) if (old.0,old.1)==(k.0,k.1)) {
            return;
        }
        self.preview = None;
        self.wrapped = None;
        self.offset = 0;
        self.max_offset = 0;
        let Some(key) = key else {
            self.expanded = false;
            return;
        };
        let body = self.db().and_then(|db| {
            Ok(db.query_row(
                "SELECT substr(body,1,8193) FROM memos WHERE id=? AND revision=?",
                [key.0, key.1],
                |r| r.get::<_, String>(0),
            )?)
        });
        match body {
            Ok(mut text) => {
                if let Some((end, _)) = text.char_indices().nth(8192) {
                    text.truncate(end);
                    text.push_str("\n\n");
                    text.push_str(tr("Open the memo to continue reading."));
                }
                self.preview = Some((key, text));
            }
            Err(err) => self.note = err.to_string(),
        }
    }

    pub(super) fn to_agent(&self, ctx: &mut Ctx) -> Handled {
        if let Some((key, _)) = &self.preview {
            ctx.run("agent.memo_draft", vec![key.0.to_string()]);
        }
        Handled::Yes
    }

    pub(super) fn scroll(&mut self, by: isize) {
        if self.layout.preview.height > 0 {
            self.offset = self.offset.saturating_add_signed(by).min(self.max_offset);
        }
    }

    pub(super) fn pointer(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        let over = |r| contains(r, ev.column, ev.row);
        if ev.kind == MouseEventKind::Down(MouseButton::Left) {
            if let Some(&(_, key)) = self.hits.iter().find(|(r, _)| over(*r)) {
                return if key == K::Char('a') {
                    self.to_agent(ctx)
                } else {
                    self.press(key)
                };
            }
        }
        if let Mode::Organize(p) = &mut self.mode {
            if ev.kind == MouseEventKind::Down(MouseButton::Left) && p.click(ev.row) {
                return Handled::Yes;
            }
        }
        if !matches!(self.mode, Mode::Browse) {
            return Handled::No;
        }
        match ev.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = ev.kind == MouseEventKind::ScrollUp;
                if over(self.layout.preview) {
                    self.scroll(if up { -3 } else { 3 });
                } else if over(self.layout.list) {
                    return self.press(if up { K::Up } else { K::Down });
                }
            }
            MouseEventKind::Down(MouseButton::Left) if over(self.layout.list) => {
                let index = self.first + usize::from(ev.row - self.layout.list.y);
                if index < self.rows.len() {
                    self.expanded = self.layout.preview.is_empty();
                    self.selected = index;
                    self.load_preview();
                }
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }

    pub(super) fn browse(&mut self, area: Rect, buf: &mut Buffer) {
        self.hits.clear();
        self.layout = Layout::default();
        if area.is_empty() {
            return;
        }
        let accent = Style::default().fg(Color::LightCyan);
        let muted = Style::default().fg(Color::Rgb(143, 166, 190));
        let row = |x, y, w| Rect::new(area.x + x, area.y + y, w, 1);
        let width = area.width;
        let mut header = Line::from(vec![
            Span::styled(format!("  {}  {}  ", tr("Memos"), self.rows.len()), accent),
            Span::styled("Markdown  ·  LaTeX", muted),
        ]);
        if !self.filter.is_empty() {
            header.push_span(Span::styled(
                format!("   {}  {}", tr("Find"), self.filter),
                accent,
            ));
        }
        header.render(row(0, 0, width), buf);
        let (mut x, mut y) = (0, 1);
        for (key, label) in [
            (K::Char('n'), "n New"),
            (K::Enter, "Enter Edit"),
            (
                K::Char(' '),
                if self.expanded {
                    "Space List"
                } else {
                    "Space Preview"
                },
            ),
            (K::Char('a'), "a Agent draft"),
            (K::Char('f'), "Ctrl+F Filter"),
            (K::Delete, "Del Delete"),
            (K::F(3), "Folder and tags"),
            (K::F(4), "Folders and tags"),
        ] {
            if self.rows.is_empty() && !matches!(key, K::Char('n' | 'f') | K::F(4)) {
                continue;
            }
            let part = Span::styled(
                format!(" {} ", tr(label)),
                Style::default().bg(Color::Rgb(33, 50, 69)),
            );
            let w = part.width() as u16;
            if w > width {
                continue;
            }
            if x + w > width {
                x = 0;
                y += 1;
            }
            if y >= area.height.saturating_sub(1) {
                break;
            }
            part.render(row(x, y, w), buf);
            self.hits.push((Rect::new(x, y, w, 1), key));
            x += w + 1;
        }
        y += 1;
        if y >= area.height {
            return;
        }
        if !self.note.is_empty() || self.rows.is_empty() {
            let message = if self.note.is_empty() {
                tr("No memos found · n New or Ctrl+F Find")
            } else {
                &self.note
            };
            Line::styled(message, Style::default().fg(Color::Yellow)).render(row(0, y, width), buf);
            y += 1;
        }
        if y >= area.height || self.rows.is_empty() {
            return;
        }
        let left = if self.expanded {
            0
        } else if width >= 72 {
            width.min(120) * 2 / 5
        } else {
            width
        };
        let top = y + 1;
        let height = area.height - top;
        if left > 0 {
            self.layout.list = Rect::new(0, top, left, height);
            self.first = (self.selected + 1).saturating_sub(height as usize);
            Line::styled(format!("  {}", tr("Updated")), muted).render(row(0, y, left), buf);
            for (j, (_, title, when)) in self
                .rows
                .iter()
                .enumerate()
                .skip(self.first)
                .take(height as usize)
            {
                let selected = j == self.selected;
                let date = if left >= 42 {
                    when.as_str()
                } else {
                    when.get(5..10).unwrap_or("")
                };
                let style = if selected {
                    accent.bg(Color::Rgb(34, 67, 83))
                } else {
                    Style::default()
                };
                let line = row(0, top + (j - self.first) as u16, left);
                buf.set_style(line, style);
                Line::from(vec![
                    Span::styled(
                        format!("{} {date}  ", if selected { "›" } else { " " }),
                        if selected { accent } else { muted },
                    ),
                    Span::raw(title.as_str()),
                ])
                .render(line, buf);
            }
        }
        if left == width {
            return;
        }
        if left > 0 {
            for i in y..area.height {
                Span::styled("│", muted).render(row(left, i, 1), buf);
            }
        }
        let Some((key, text)) = &self.preview else {
            return;
        };
        let start = (left + 2).min(width);
        let w = width - start;
        if w == 0 {
            return;
        }
        Line::from(vec![
            Span::styled(format!("#{}  ", key.0), muted),
            Span::styled(self.rows[self.selected].1.as_str(), accent),
            Span::styled(
                format!("   {}", self.tags.get(&key.0).map_or("", String::as_str)),
                muted,
            ),
        ])
        .render(row(start, y, w), buf);
        self.layout.preview = Rect::new(start, top, w, height);
        if self.wrapped.as_ref().is_some_and(|(width, _)| *width != w) {
            self.wrapped = None;
        }
        let (_, lines) = self.wrapped.get_or_insert_with(|| {
            (
                w,
                robotou_agent::markdown::render(text, w as usize, Span::raw("")),
            )
        });
        self.max_offset = lines.len().saturating_sub(height as usize);
        self.offset = self.offset.min(self.max_offset);
        for (i, line) in lines
            .iter()
            .skip(self.offset)
            .take(height as usize)
            .enumerate()
        {
            line.render(row(start, top + i as u16, w), buf);
        }
    }
}

//! Local memo tree and read-only preview inside the plugin.
use super::*;
use robotou_core::hitmap::contains;

#[derive(Default)]
pub(super) struct Layout {
    // Mouse events are relative to the pane, even when rendered in a modal.
    pub(super) list: Rect,
    preview: Rect,
    width: u16,
}
impl Layout {
    pub(super) fn page(&self) -> isize {
        self.preview.height.saturating_sub(1).max(1) as isize
    }
}

impl Notebook {
    pub(super) fn load_preview(&mut self) {
        let key = self
            .rows
            .get(self.selected)
            .filter(|_| self.tree.heading.is_none())
            .map(|r| r.0);
        if matches!((&self.preview, key), (Some((old,_)), Some(k)) if (old.0,old.1)==(k.0,k.1)) {
            return;
        }
        self.rich.clear();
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
                "SELECT body FROM memos WHERE id=? AND revision=? AND length(CAST(body AS BLOB)) <= ?",
                params![key.0, key.1, MAX_BODY_BYTES as i64],
                |r| r.get::<_, String>(0),
            )?)
        });
        match body {
            Ok(text) => self.preview = Some((key, text)),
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
        if over(self.layout.preview) {
            if let Some(pane) = self.rich.active() {
                let mut local = ev;
                local.column -= self.layout.preview.x;
                local.row -= self.layout.preview.y;
                return pane.handle_mouse(local, ctx);
            }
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
                let slot = usize::from(ev.row - self.layout.list.y);
                let index = self.tree.sticky.source(self.first, slot);
                if matches!(self.tree.nodes.get(index), Some(tree::Node::Memo(_))) {
                    self.expanded = self.layout.list.width < 72
                        && self.layout.preview.is_empty()
                        && self.layout.list.width == self.layout.width;
                }
                self.tree_select(index, !self.tree.sticky.pinned(slot));
                if ctx.double_click()
                    && matches!(self.tree.nodes.get(index), Some(tree::Node::Memo(_)))
                {
                    return self.press(K::Enter);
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
        let mut header = Line::from(vec![Span::styled(
            format!("  {}  {}  ", tr("Memos"), self.rows.len()),
            accent,
        )]);
        if !self.filter.is_empty() {
            header.push_span(Span::styled(
                format!("   {}  {}", tr("Find"), self.filter),
                accent,
            ));
        }
        if self.filter.is_empty() && width >= 36 {
            header.push_span(Span::styled("Markdown  ·  LaTeX", muted));
        }
        header.render(row(0, 0, width), buf);
        let (mut x, mut y) = (0, 1);
        for (key, label) in [
            (K::Char('n'), "New"),
            (K::Enter, "Edit"),
            (K::Char(' '), if self.expanded { "List" } else { "Preview" }),
            (K::Char('f'), "Filter"),
            (K::Delete, "Delete"),
            (K::F(3), "Organize memo"),
            (K::F(4), "Manage folders"),
        ] {
            if self.preview.is_none() && !matches!(key, K::Char('n' | 'f') | K::F(4)) {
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
            if y > (if area.height >= 8 { 2 } else { 1 }) || y >= area.height.saturating_sub(1) {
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
            let message = if !self.note.is_empty() {
                &self.note
            } else if !self.filter.is_empty() || self.folder.is_some() || !self.tag.is_empty() {
                tr("No memos found · Esc Clear filter · n New")
            } else {
                tr("No memos found · n New or Ctrl+F Find")
            };
            Line::styled(message, Style::default().fg(Color::Yellow)).render(row(0, y, width), buf);
            y += 1;
        }
        if y >= area.height || self.tree.nodes.is_empty() {
            return;
        }
        let left = if self.expanded {
            0
        } else if width >= 72 {
            (width * 7 / 20).clamp(24, 42)
        } else {
            width
        };
        let top = y + 1;
        let height = area.height - top;
        self.layout.width = width;
        if left > 0 {
            self.layout.list = Rect::new(0, top, left, height);
            let cursor = self.cursor();
            let nodes = &self.tree.nodes;
            self.tree.sticky = robotou_core::StickyRows::follow(
                &mut self.first,
                height.into(),
                nodes.len(),
                cursor,
                |i| usize::from(matches!(nodes[i], tree::Node::Memo(_))),
            );
            Line::styled(format!("  {}", tr("Folders")), muted).render(row(0, y, left), buf);
            for slot in 0..usize::from(height).min(nodes.len().saturating_sub(self.first)) {
                let j = self.tree.sticky.source(self.first, slot);
                let node = &nodes[j];
                let line = row(0, top + slot as u16, left);
                let (label, style) = match *node {
                    tree::Node::Folder(id) => {
                        let name = self
                            .tree
                            .folders
                            .iter()
                            .find(|(key, _)| *key == id)
                            .map_or(tr("Unfiled"), |(_, name)| name.as_str());
                        let arrow = if self.tree.closed.contains(&id) {
                            "▸"
                        } else {
                            "▾"
                        };
                        (format!(" {arrow}  {name}"), accent)
                    }
                    tree::Node::Memo(index) => {
                        (format!("    ▤  {}", self.rows[index].1), Style::default())
                    }
                };
                let style = if j == cursor {
                    accent.bg(Color::Rgb(34, 67, 83))
                } else {
                    self.tree.sticky.style(slot, style)
                };
                buf.set_style(line, style);
                Line::styled(label, style).render(line, buf);
            }
        }
        if left == width {
            self.rich.clear();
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
        let start = if left == 0 { 0 } else { (left + 2).min(width) };
        let w = width - start;
        if w == 0 {
            return;
        }
        let title = if let Some(href) = self.rich.link() {
            let safe: String = href.chars().filter(|c| !c.is_control()).take(150).collect();
            Line::styled(format!("↗ {safe}"), accent)
        } else {
            let mut title = Line::default();
            if self.rich.failed() {
                title.push_span(Span::styled(format!("{} · ", tr("Text preview")), muted));
            }
            title.push_span(Span::styled(self.rows[self.selected].1.as_str(), accent));
            title.push_span(Span::styled(
                format!("  {}", self.rows[self.selected].2),
                muted,
            ));
            if let Some(tags) = self.tags.get(&key.0) {
                title.push_span(Span::styled(format!("   {tags}"), muted));
            }
            title
        };
        title.render(row(start, y, w), buf);
        self.layout.preview = Rect::new(start, top, w, height);
        if self
            .rich
            .draw(Rect::new(area.x + start, area.y + top, w, height), buf)
        {
            return;
        }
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

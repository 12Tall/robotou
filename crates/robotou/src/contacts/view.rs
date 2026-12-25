use super::*;
use ratatui::{
    style::{Color, Modifier, Style},
    widgets::{Paragraph, Widget, Wrap},
};
use robotou_core::{
    cells,
    graphics::{self, Raster},
};
use std::sync::Arc;

fn qr(code: &qrcode::QrCode, area: Rect, buf: &mut Buffer) {
    if let Some((cw, ch)) = graphics::cell_size() {
        let modules = code.width() + 8;
        let scale = (usize::from(cw) * usize::from(area.width))
            .min(usize::from(ch) * usize::from(area.height))
            / modules;
        if scale >= 2 {
            let side = scale * modules;
            let mut rgb = vec![255; side * side * 3];
            for y in 0..code.width() {
                for x in 0..code.width() {
                    if code[(x, y)] == qrcode::Color::Dark {
                        for dy in 0..scale {
                            let i = (((y + 4) * scale + dy) * side + (x + 4) * scale) * 3;
                            rgb[i..i + scale * 3].fill(0);
                        }
                    }
                }
            }
            graphics::raster(
                area,
                side as u32,
                side as u32,
                Raster::ModalPhoto(Arc::new(rgb)),
            );
            return;
        }
    } else {
        let text = code
            .render::<qrcode::render::unicode::Dense1x2>()
            .quiet_zone(true)
            .build();
        if text.lines().count() <= area.height as usize && code.width() + 8 <= area.width as usize {
            let w = code.width() as u16 + 8;
            let rect = Rect::new(area.x + (area.width - w) / 2, area.y, w, area.height);
            Paragraph::new(text)
                .style(
                    Style::reset()
                        .fg(Color::Rgb(0, 0, 0))
                        .bg(Color::Rgb(255, 255, 255)),
                )
                .render(rect, buf);
            return;
        }
    }
    Paragraph::new(tr("Resize for QR code")).render(area, buf);
}

impl Book {
    pub(super) fn draw(&mut self, a: Rect, b: &mut Buffer) {
        self.hits.clear();
        self.detail = Rect::default();
        self.max = 0;
        if a.width < 3 || a.height < 3 {
            return;
        }
        let width = a.width as usize;
        let accent = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        let on = Style::default().fg(Color::Black).bg(Color::Cyan);
        let mut x = 0u16;
        let mut bar_y = a.y;
        let max_bar_y = if a.height >= 6 { a.y + 1 } else { a.y };
        let mut button = |title: &str, key: KeyEvent| {
            let text = format!(" {} ", tr(title));
            let full = cells::width(&text) as u16;
            if x > 0 && x + full > a.width && bar_y < max_bar_y {
                x = 0;
                bar_y += 1;
            }
            let len = full;
            if x + len <= a.width {
                b.set_stringn(
                    a.x + x,
                    bar_y,
                    text,
                    len as usize,
                    Style::default().bg(Color::DarkGray).fg(Color::White),
                );
                self.hits
                    .push((Rect::new(x, bar_y - a.y, len, 1), Hit::Key(key)));
                x += len + 1;
            }
        };
        match &mut self.mode {
            Mode::Edit(f) if f.discard => {
                button("Cancel", K::Esc.into());
                button("Discard", K::Char('y').into());
            }
            Mode::Edit(f) if f.choices.is_open() => {
                button("apply", K::Tab.into());
                button("Close", K::Esc.into());
            }
            Mode::Edit(f) => {
                button("Save", KeyEvent::new(K::Char('s'), M::CONTROL));
                button("Cancel", K::Esc.into());
                button("Add field", K::F(3).into());
                button("Add relationship", K::F(4).into());
                if f.at >= LABELS.len() {
                    button("Remove pair", KeyEvent::new(K::Delete, M::CONTROL));
                }
            }
            Mode::Search(_) => {
                button("Find", K::Enter.into());
                button("Cancel", K::Esc.into());
            }
            Mode::Delete(_) => {
                button("Cancel", K::Esc.into());
                button("Delete", K::Char('y').into());
            }
            Mode::Browse => {
                button("New contact", K::Char('n').into());
                button("Find", KeyEvent::new(K::Char('f'), M::CONTROL));
                if !self.visible.is_empty() {
                    button("Edit", K::F(2).into());
                    button("Delete", K::Delete.into());
                }
            }
        }
        let top = bar_y + 1;
        let body = Rect::new(a.x, top, a.width, a.bottom().saturating_sub(top + 1));
        let h = body.height as usize;
        match &mut self.mode {
            Mode::Edit(f) if f.discard => {
                Paragraph::new(tr("Discard unsaved changes? y discard · Esc keep editing"))
                    .wrap(Wrap { trim: false })
                    .render(body, b);
            }
            Mode::Edit(f) => {
                let first = (f.at + 1).saturating_sub(h);
                let col = (a.width / 3).min(19);
                let mut field = Rect::default();
                for (j, d) in f.fields.iter().enumerate().skip(first).take(h) {
                    let y = body.y + (j - first) as u16;
                    let active = f.at == j;
                    let style = if active { on } else { accent };
                    b.set_stringn(
                        a.x,
                        y,
                        tr(f.label(j)),
                        col.saturating_sub(1) as usize,
                        style,
                    );
                    let w = a.width - col;
                    let text = if active {
                        d.prompt(w.saturating_sub(2))
                    } else {
                        cells::cut(&d.value(), w as usize)
                    };
                    let value_style = if active {
                        Style::default().bg(Color::DarkGray).fg(Color::White)
                    } else {
                        Style::default()
                    };
                    if active {
                        b.set_style(Rect::new(a.x + col, y, w, 1), value_style);
                    }
                    b.set_stringn(a.x + col, y, text, w as usize, value_style);
                    if active {
                        field = Rect::new(a.x + col, y, w, 1);
                        if f.dropdown() {
                            b.set_string(a.right() - 1, y, "▾", accent);
                        }
                    }
                    self.hits
                        .push((Rect::new(0, y - a.y, a.width, 1), Hit::Field(j)));
                }
                f.choices.render(body, field, (a.x, a.y), b);
            }
            Mode::Search(d) => {
                b.set_stringn(a.x, body.y, d.prompt(a.width), width, accent);
            }
            Mode::Delete(target) => {
                if let Some(p) = self.people.iter().find(|p| p.key == Some(*target)) {
                    Paragraph::new(t!("Delete {name} and all relationships?", name = p.label()))
                        .wrap(Wrap { trim: false })
                        .render(body, b);
                }
            }
            Mode::Browse => {
                let mut list = (a.width / 3).min(38);
                if graphics::cell_size().is_none() {
                    if let Some(code) = &self.qr {
                        let modules = code.width() as u16 + 8;
                        if a.width >= modules && body.height >= modules.div_ceil(2) + 3 {
                            list = list.min(a.width.saturating_sub(modules + 1));
                        }
                    }
                }
                let wide = a.width >= 55 && list >= 14;
                if !wide {
                    list = a.width;
                }
                let count = if wide {
                    h
                } else {
                    (h / 4).clamp(1, 5).min(self.visible.len().max(1))
                };
                let first = self
                    .selected
                    .saturating_sub(count / 2)
                    .min(self.visible.len().saturating_sub(count));
                for (i, &index) in self.visible.iter().enumerate().skip(first).take(count) {
                    let p = &self.people[index];
                    let y = body.y + (i - first) as u16;
                    let style = if i == self.selected {
                        on
                    } else {
                        Style::default()
                    };
                    let label = format!(" {}  {}", p.fields[0], p.fields[COMPANY]);
                    b.set_style(Rect::new(a.x, y, list, 1), style);
                    b.set_stringn(
                        a.x,
                        y,
                        cells::cut(&label, list as usize),
                        list as usize,
                        style,
                    );
                    self.hits
                        .push((Rect::new(0, y - a.y, list, 1), Hit::Row(i)));
                }
                if self.visible.is_empty() {
                    let msg = if self.filter.is_empty() {
                        tr("No contacts here. Press n to add one.")
                    } else {
                        tr("No matching contacts · Esc clear filter · n new")
                    };
                    Paragraph::new(msg)
                        .style(accent)
                        .wrap(Wrap { trim: false })
                        .render(body, b);
                } else {
                    let mut detail = if wide {
                        Rect::new(a.x + list + 1, body.y, a.width - list - 1, body.height)
                    } else {
                        Rect::new(
                            a.x,
                            body.y + count as u16,
                            a.width,
                            body.height - count as u16,
                        )
                    };
                    self.detail =
                        Rect::new(detail.x - a.x, detail.y - a.y, detail.width, detail.height);
                    let p = &self.people[self.visible[self.selected]];
                    if wide {
                        for y in body.y..body.bottom() {
                            b.set_string(a.x + list, y, "│", Style::default().fg(Color::DarkGray));
                        }
                    }
                    if let Some(code) = &self.qr {
                        let modules = code.width() as u16 + 8;
                        let (w, h) = if let Some((cw, ch)) = graphics::cell_size() {
                            let scale = (u32::from(cw) * 22 / u32::from(modules)).clamp(2, 6);
                            let side = u32::from(modules) * scale;
                            (
                                side.div_ceil(u32::from(cw)) as u16,
                                side.div_ceil(u32::from(ch)) as u16,
                            )
                        } else {
                            (modules, modules.div_ceil(2))
                        };
                        if detail.width >= w + 23 && detail.height >= h {
                            let area = Rect::new(detail.right() - w, detail.y, w, h);
                            detail.width -= w + 1;
                            qr(code, area, b);
                        } else if detail.width >= w && detail.height >= h + 3 {
                            let area = Rect::new(
                                detail.x + (detail.width - w) / 2,
                                detail.bottom() - h,
                                w,
                                h,
                            );
                            detail.height -= h;
                            qr(code, area, b);
                        } else if detail.height >= 3 {
                            detail.height -= 1;
                            b.set_stringn(
                                detail.x,
                                detail.bottom(),
                                tr("Resize for QR code"),
                                detail.width as usize,
                                Style::default().fg(Color::Yellow),
                            );
                        }
                    } else if detail.height >= 3 {
                        detail.height -= 1;
                        b.set_stringn(
                            detail.x,
                            detail.bottom(),
                            tr("Contact details too long for QR"),
                            detail.width as usize,
                            Style::default().fg(Color::Yellow),
                        );
                    }
                    if detail.height >= 6 {
                        if let Some(photo) = self
                            .photo
                            .as_mut()
                            .filter(|_| graphics::cell_size().is_some())
                        {
                            photo.draw(Rect::new(detail.x, detail.y, 10.min(detail.width), 4));
                            detail.y += 4;
                            detail.height -= 4;
                        }
                    }
                    if detail.height > 0 {
                        b.set_stringn(detail.x, detail.y, p.label(), detail.width as usize, accent);
                        detail.y += 1;
                        detail.height -= 1;
                        let mut lines = Vec::new();
                        for (label, v) in LABELS.iter().zip(&p.fields).skip(1) {
                            if !v.is_empty() {
                                lines.push(format!("{}  {v}", tr(label)));
                            }
                        }
                        for (label, v) in &p.extras {
                            lines.push(format!("{label}  {v}"));
                        }
                        for (peer, rel) in &p.links {
                            if let Some(other) =
                                self.people.iter().find(|other| other.id() == *peer)
                            {
                                lines.push(format!("→ {rel} · {}", other.label()));
                            }
                        }
                        for other in &self.people {
                            for (_, rel) in other.links.iter().filter(|(id, _)| *id == p.id()) {
                                lines.push(format!("← {rel} · {}", other.label()));
                            }
                        }
                        let detail_text =
                            Paragraph::new(lines.join("\n")).wrap(Wrap { trim: false });
                        self.max = detail_text
                            .line_count(detail.width.max(1))
                            .saturating_sub(detail.height as usize);
                        self.offset = self.offset.min(self.max);
                        detail_text
                            .scroll((self.offset as u16, 0))
                            .render(detail, b);
                    }
                }
            }
        }
        let status = if !self.note.is_empty() {
            self.note.clone()
        } else {
            match &self.mode {
                Mode::Edit(f) if f.discard => String::new(),
                Mode::Edit(f) => {
                    let label = tr(f.label(f.at));
                    let current = f.at + 1;
                    let total = f.fields.len();
                    if f.at == 0 {
                        t!(
                            "{current}/{total}  {label} · Required",
                            current,
                            total,
                            label
                        )
                    } else {
                        format!("{current}/{total}  {label}")
                    }
                }
                Mode::Browse => {
                    let filter = if self.filter.is_empty() {
                        String::new()
                    } else {
                        format!("{} {}  ", tr("Find"), self.filter)
                    };
                    format!(
                        "{}  {}  {}{}",
                        self.visible.len(),
                        tr("Address book"),
                        filter,
                        if self.current().is_some() {
                            tr("vCard · Excludes notes, avatar, custom fields and relationships")
                        } else {
                            ""
                        }
                    )
                }
                _ => String::new(),
            }
        };
        b.set_stringn(
            a.x,
            a.bottom() - 1,
            status,
            width,
            Style::default().fg(Color::Yellow),
        );
    }
}

//! Pixel panel on the desktop surface. Drawing and pointer handling use
//! the same logical cells, independent of workspace zoom.
mod add;
use super::*;
use paint::{Canvas, Painter};
use ratatui::crossterm::event::{
    Event, KeyCode as Key, KeyEventKind, MouseButton, MouseEventKind as Mouse,
};
use robotou_core::i18n::tr;
use unicode_width::UnicodeWidthChar;

const WIDTH: usize = 46;
const HEIGHT: usize = 18;
const THUMB: usize = 10;
const STEP: usize = THUMB + 1;
fn thumb_left(count: usize) -> usize {
    (WIDTH + 1 - count * STEP) / 2
}

const FG: u32 = 0xe9eafa;
const MUTED: u32 = 0xb1b9ce;
const ACCENT: u32 = 0xc5acff;
const BASE: u32 = 0x1a2032;
const ACTIVE: u32 = 0x40345f;

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
enum Control {
    #[default]
    Toggle,
    Reset,
    Close,
    Picture,
    Opacity,
    Blur,
    Play,
    Interval,
    Previous,
    Next,
    Like,
    Dislike,
    Undo,
    Upload,
    Url,
    Clear,
    Credits,
}
use Control::*;
const ORDER: [Control; 17] = [
    Toggle, Reset, Close, Picture, Opacity, Blur, Play, Interval, Previous, Next, Like, Dislike,
    Undo, Upload, Url, Clear, Credits,
];
#[derive(Default)]
pub(super) struct Panel {
    pub(super) open: bool,
    focus: Control,
    drag: Option<Control>,
    captured: bool,
    import: Option<add::Form>,
    credits: bool,
    confirm: bool,
    yes: bool,
    pos: (usize, usize),
    cell: usize,
    indices: Vec<usize>,
    pub(super) thumbs: Vec<Vec<u32>>,
}
impl Panel {
    pub(super) fn confirming(&self) -> bool {
        self.confirm || self.credits || self.import.is_some()
    }
    fn at(&self, point: (usize, usize)) -> Option<(usize, usize)> {
        let x = point.0.checked_sub(self.pos.0)? / self.cell.max(1);
        let dy = point.1.checked_sub(self.pos.1)?;
        if dy >= HEIGHT * 2 * self.cell {
            return None;
        }
        let y = dy.saturating_sub(self.cell) / (2 * self.cell.max(1));
        (x < WIDTH && y < HEIGHT).then_some((x, y))
    }
    fn step(&mut self, delta: isize) {
        let i = ORDER.iter().position(|v| *v == self.focus).unwrap_or(0);
        self.focus = ORDER[(i as isize + delta).rem_euclid(ORDER.len() as isize) as usize];
    }
}

impl Background {
    pub(in crate::desktop) fn open(&mut self) {
        if self.likes.asking() {
            self.likes.later();
        }
        self.panel.open = true;
        self.panel.focus = if self.excluded(self.settings.index) {
            Undo
        } else if self.settings.enabled {
            Picture
        } else {
            Toggle
        };
        self.panel.credits = false;
        self.panel.confirm = false;
        self.panel.drag = None;
    }
    pub(in crate::desktop) fn close(&mut self) {
        self.panel.open = false;
        self.panel.import = None;
        self.panel.drag = None;
        self.panel.confirm = false;
        self.panel.credits = false;
        self.persist();
    }

    fn available_control(&self, control: Control) -> bool {
        match control {
            Like | Dislike | Picture | Previous | Next => !self.excluded(self.settings.index),
            Undo => self.last_excluded().is_some(),
            _ => true,
        }
    }

    fn step_focus(&mut self, delta: isize) {
        loop {
            self.panel.step(delta);
            if self.available_control(self.panel.focus) {
                break;
            }
        }
    }

    fn activate(&mut self, control: Control, step: i32, absolute: Option<usize>) {
        if !self.available_control(control) {
            return;
        }
        let s = &mut self.settings;
        self.panel.focus = control;
        match control {
            Toggle => {
                s.enabled = !s.enabled;
                let i = s.index;
                self.select(i);
            }
            Reset => {
                *s = Settings {
                    enabled: s.enabled,
                    ..Settings::default()
                };
                self.select(0);
            }
            Close => return self.close(),
            Picture | Next | Previous => {
                let offset = match control {
                    Previous => -1,
                    Next => 1,
                    _ => step,
                };
                let i = absolute.unwrap_or_else(|| cycle(s.index, offset, self.gallery.len()));
                let Some(next) = self.next_allowed(i, if offset < 0 { -1 } else { 1 }) else {
                    return;
                };
                self.settings.enabled = true;
                self.select(next);
            }
            Opacity => {
                s.opacity = absolute.map_or_else(
                    || (i32::from(s.opacity) + step * 2).clamp(0, 100) as u8,
                    |v| v as u8,
                )
            }
            Blur => {
                s.blur = absolute.map_or_else(
                    || (i32::from(s.blur) + step).clamp(0, 12) as u8,
                    |v| v as u8,
                )
            }
            Play => {
                if !s.enabled {
                    s.enabled = true;
                    s.playing = true;
                    let i = s.index;
                    self.select(i)
                } else {
                    s.playing = !s.playing;
                }
            }
            Interval => {
                let i = INTERVALS.iter().position(|v| *v == s.seconds).unwrap_or(1);
                s.seconds = INTERVALS[(i as i32 + if step < 0 { -1 } else { 1 })
                    .rem_euclid(INTERVALS.len() as i32)
                    as usize];
                self.elapsed = Duration::ZERO;
            }
            Like => return self.like(self.settings.index),
            Dislike => {
                self.exclude(self.settings.index);
                self.panel.focus = Undo;
                return;
            }
            Undo => {
                self.restore_last();
                self.panel.focus = Picture;
                return;
            }
            Upload | Url => {
                let mut form = add::Form::new(control == Url);
                if control == Upload {
                    form.start(None);
                }
                self.panel.import = Some(form);
                return;
            }
            Clear => {
                self.panel.confirm = true;
                self.panel.yes = false;
                return;
            }
            Credits => {
                self.panel.credits = true;
                return;
            }
        }
        self.changed();
    }

    fn confirm(&mut self, yes: bool) {
        self.panel.confirm = false;
        if yes {
            self.clear_pending = true;
            self.need_load = false;
            self.need_fetch = false;
            self.reading = None;
            self.clear_result = None;
            if !self.gallery.picture(self.settings.index).imported() {
                self.image = None;
                self.origin = Origin::Preview;
            } else if self.image.is_none() {
                self.need_load = true;
            }
            self.elapsed = Duration::ZERO;
        }
    }

    fn key(&mut self, key: Key, repeat: bool) {
        if repeat && !matches!(key, Key::Left | Key::Right) {
            return;
        }
        if self.panel.credits {
            if matches!(key, Key::Esc | Key::Enter | Key::Char(' ')) {
                self.panel.credits = false
            }
            return;
        }
        if self.panel.confirm {
            match key {
                Key::Esc => self.confirm(false),
                Key::Left | Key::Right | Key::Tab | Key::BackTab if !repeat => {
                    self.panel.yes = !self.panel.yes
                }
                Key::Enter | Key::Char(' ') => self.confirm(self.panel.yes),
                _ => (),
            }
            return;
        }
        match key {
            Key::Esc => self.close(),
            Key::Char('u') => self.activate(Upload, 1, None),
            Key::Char('n') => self.activate(Url, 1, None),
            Key::Tab | Key::Down => self.step_focus(1),
            Key::BackTab | Key::Up => self.step_focus(-1),
            Key::Left | Key::Right => {
                let delta = if key == Key::Left { -1 } else { 1 };
                match self.panel.focus {
                    Picture | Opacity | Blur | Interval => {
                        self.activate(self.panel.focus, delta, None)
                    }
                    _ => self.step_focus(delta as isize),
                }
            }
            Key::Enter | Key::Char(' ') => self.activate(self.panel.focus, 1, None),
            Key::F(5) if self.settings.enabled => {
                self.retry_at = None;
                self.next_refresh = 0;
                self.backup.retry();
                self.select(self.settings.index)
            }
            _ => (),
        }
    }

    fn slide(&mut self, c: Control, x: usize) {
        let u = self.panel.cell.max(1);
        let span = 24 * u;
        let dx = x.saturating_sub(self.panel.pos.0 + 13 * u).min(span);
        let limit = if c == Opacity { 100 } else { 12 };
        self.activate(c, 0, Some((dx * limit + span / 2) / span));
    }
    fn mouse(&mut self, kind: Mouse, point: (usize, usize)) {
        match kind {
            Mouse::Up(_) => {
                self.panel.drag = None;
                return;
            }
            Mouse::Drag(MouseButton::Left) => {
                if let Some(c) = self.panel.drag {
                    self.slide(c, point.0)
                }
                return;
            }
            Mouse::Down(MouseButton::Left) => self.panel.drag = None,
            _ => return,
        }
        let Some((x, y)) = self.panel.at(point) else {
            if self.panel.import.is_some() {
                self.panel.import = None;
            } else if self.panel.confirming() {
                self.key(Key::Esc, false)
            } else {
                self.close()
            }
            return;
        };
        let dy = point.1 - self.panel.pos.1;
        if dy < self.panel.cell {
            return;
        }
        if let Some(form) = &mut self.panel.import {
            if form.click(x, y) {
                self.panel.import = None;
            }
            return;
        }
        if self.panel.credits {
            self.panel.credits = false;
            return;
        }
        if self.panel.confirm {
            match (x, y) {
                (6..=20, 9) => self.confirm(false),
                (25..=39, 9) => self.confirm(true),
                _ => (),
            }
            return;
        }
        let c = match (x, y) {
            (24..=32, 0) => Toggle,
            (34..=40, 0) => Reset,
            (42..=44, 0) => Close,
            (1..=44, 1..=4) => {
                if !(4 * self.panel.cell..10 * self.panel.cell).contains(&dy) {
                    return;
                }
                if let Some(dx) = x.checked_sub(thumb_left(self.panel.indices.len())) {
                    if let Some(&i) = self
                        .panel
                        .indices
                        .get(dx / STEP)
                        .filter(|_| dx % STEP < THUMB)
                    {
                        self.activate(Picture, 0, Some(i));
                    }
                }
                return;
            }
            (12..=37, 7..=8) => Opacity,
            (12..=37, 9..=10) => Blur,
            (2..=13, 11) => Play,
            (15..=26, 11) => Interval,
            (29..=35, 11) => Previous,
            (37..=43, 11) => Next,
            (2..=16, 13) => Like,
            (18..=28, 13) => Dislike,
            (30..=43, 13) => Undo,
            (2..=10, 15) => Upload,
            (12..=20, 15) => Url,
            (22..=33, 15) => Clear,
            (35..=43, 15) => Credits,
            _ => return,
        };
        if matches!(c, Opacity | Blur) {
            self.panel.drag = Some(c);
            self.slide(c, point.0)
        } else {
            self.activate(c, 1, None)
        }
    }

    pub(in crate::desktop) fn input(&mut self, event: &Event, point: (usize, usize)) -> bool {
        // A press can dismiss the panel. Keep its drag/release away from
        // the editor and any terminal that forwards mouse input.
        match event {
            Event::FocusLost => {
                self.panel.captured = false;
                self.panel.drag = None;
                return false;
            }
            Event::Mouse(m) => match m.kind {
                Mouse::Down(_) => self.panel.captured = self.panel.open,
                Mouse::Drag(_) if self.panel.captured && !self.panel.open => return true,
                Mouse::Up(_) if std::mem::take(&mut self.panel.captured) && !self.panel.open => {
                    return true
                }
                _ => (),
            },
            _ => (),
        }
        if !self.panel.open {
            return false;
        }
        match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                if let Some(form) = &mut self.panel.import {
                    if form.key(*k) {
                        self.panel.import = None;
                    }
                } else if !matches!(k.code, Key::Char('u' | 'n')) || k.modifiers.is_empty() {
                    self.key(k.code, k.kind == KeyEventKind::Repeat)
                }
            }
            Event::Paste(text) => {
                if let Some(form) = &mut self.panel.import {
                    form.insert(text);
                }
            }
            Event::Mouse(m) => self.mouse(m.kind, point),
            Event::Key(_) => (),
            _ => return false,
        }
        true
    }
}

struct Card<'a, 'b> {
    canvas: Canvas<'a>,
    painter: &'b mut Painter,
    u: usize,
    left: usize,
    top: usize,
    focus: Control,
}

impl Card<'_, '_> {
    fn rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        self.canvas.rect(self.left + x, self.top + y, w, h, color)
    }
    fn text(&mut self, x: usize, y: usize, value: &str, color: u32) {
        let mut col = x;
        for ch in value.chars() {
            let width = ch.width().unwrap_or(1);
            if col + width > WIDTH - 1 {
                break;
            }
            self.painter.glyph(
                &mut self.canvas,
                ch.encode_utf8(&mut [0; 4]),
                self.left + col * self.u,
                self.top + (2 * y + 1) * self.u,
                color,
                false,
            );
            col += width;
        }
    }
    fn button(&mut self, c: Control, x: usize, y: usize, w: usize, label: &str) {
        let selected = self.focus == c;
        self.rect(
            x * self.u,
            (2 * y + 1) * self.u,
            w * self.u,
            2 * self.u,
            if selected { ACTIVE } else { 0x262e45 },
        );
        let label = robotou_core::cells::cut(label, w);
        let len = robotou_core::cells::width(&label);
        self.text(
            x + w.saturating_sub(len) / 2,
            y,
            &label,
            if selected { 0xe1d4ff } else { FG },
        );
    }
    fn slider(&mut self, c: Control, y: usize, label: &str, value: u8, max: u8, unit: &str) {
        self.text(2, y, label, if self.focus == c { ACCENT } else { FG });
        let u = self.u;
        let (x, h) = (13 * u, (2 * y + 2) * u);
        let progress = 24 * u * value as usize / max as usize;
        self.rect(x, h - 1, 24 * u, 3, 0x46516d);
        self.rect(x, h - 1, progress, 3, ACCENT);
        self.rect(
            x + progress - u / 2,
            h - u / 2,
            u,
            u,
            if self.focus == c { 0xffffff } else { ACCENT },
        );
        self.text(39, y, &format!("{value:>3}{unit}"), FG);
    }
    fn credits(&mut self, group: usize, art: Option<&discovery::Artwork>) {
        let author = art.map_or_else(
            || tr("Artist: @MX1951").to_owned(),
            |a| format!("{} {}", tr("Artist"), a.artist),
        );
        let title = format!("{} · {}", tr("Artwork credits"), catalog::SOURCES[group]);
        self.text(2, 0, &title, ACCENT);
        if let Some(art) = art.filter(|a| a.wallpaper) {
            self.text(2, 2, "bz.zzzmh.cn/wallpaper/", FG);
            self.text(2, 3, &art.slug, FG);
            self.text(2, 5, &art.artist, FG);
            self.text(2, 7, tr("For personal desktop wallpaper only"), ACCENT);
            self.text(2, 9, tr("No redistribution or commercial use"), FG);
            self.text(2, 14, &format!("Esc  {}", tr("Back")), MUTED);
            return;
        }
        let (lines, license) = if group == 0 {
            (
                [
                    "素材：Claude大小姐的日记本",
                    "github.com/opsCar/claude-daxiaojie-assets",
                    "角色设定：ZipZipPipe（胖次狐）",
                    "space.bilibili.com/4168597",
                    "设定图：lmy414/ai-chan-sheets",
                    "github.com/lmy414/ai-chan-sheets",
                    "CC BY-NC-SA 4.0",
                    "creativecommons.org/licenses/by-nc-sa/4.0/",
                    tr("Non-commercial use only"),
                    tr("Scaled, cropped and mirrored previews"),
                    tr("Originals load from GitHub on demand."),
                ],
                6,
            )
        } else {
            (
                [
                    tr("Source: 蓝色大肥鱼.com"),
                    "img.xn--pssy23gqgbz2d718b.com",
                    &author,
                    "CC0 1.0 Universal",
                    "creativecommons.org/publicdomain/zero/1.0/",
                    tr("No rights reserved"),
                    tr("Scaled and cropped previews"),
                    tr("Originals load from the site on demand."),
                    art.map_or(tr("Full links are in NOTICE.md"), |a| a.slug.as_str()),
                    "",
                    "",
                ],
                3,
            )
        };
        for (i, line) in lines.iter().enumerate() {
            self.text(2, i + 2, line, if i == license { ACCENT } else { FG })
        }
        self.text(2, 14, &format!("Esc  {}", tr("Back")), MUTED);
    }
}

impl Background {
    pub(in crate::desktop) fn draw_panel(
        &mut self,
        painter: &mut Painter,
        frame: &mut [u32],
        width: usize,
        cell: u16,
    ) {
        if !self.panel.open {
            return;
        }
        let height = frame.len() / width.max(1);
        let u = usize::from(cell)
            .min(width / (WIDTH + 2))
            .min(height / (2 * HEIGHT + 2))
            .max(1);
        let left = width.saturating_sub((WIDTH + 2) * u);
        let top = height.saturating_sub((HEIGHT * 2 + 5) * u);
        self.panel.pos = (left, top);
        let group = if self.gallery.picture(self.settings.index).is_wallpaper() {
            2
        } else {
            usize::from(self.settings.index >= GROUP)
        };
        let visible = self.available();
        let position = visible.iter().position(|&i| i == self.settings.index);
        let start = position.unwrap_or_default() / GROUP * GROUP;
        let page = &visible[start..(start + GROUP).min(visible.len())];
        if self.panel.cell != u
            || self.panel.indices != page
            || self.panel.thumbs.len() != page.len()
        {
            self.panel.cell = u;
            self.panel.indices = page.to_vec();
            self.panel.thumbs = page
                .iter()
                .map(|&i| {
                    render::thumbnail(&self.gallery.picture(i), (THUMB * u) as u32, (6 * u) as u32)
                })
                .collect();
        }
        let can_restore = self.last_excluded().is_some();
        if !self.available_control(self.panel.focus) {
            self.panel.focus = if visible.is_empty() { Undo } else { Picture };
        }
        let mut paint = |painter: &mut Painter| {
            painter.set_cell(u, u * 2);
            let mut card = Card {
                canvas: Canvas::new(frame, width, (u as u16, 2 * u as u16)),
                painter,
                u,
                left,
                top,
                focus: self.panel.focus,
            };
            // Rounded corners without a second window or a web view.
            for y in 0..HEIGHT * 2 * u {
                let d = y.min(HEIGHT * 2 * u - 1 - y);
                let inset = if d >= u {
                    0
                } else {
                    u - ((u * u - (u - d) * (u - d)) as f32).sqrt() as usize
                };
                card.rect(inset, y, WIDTH * u - 2 * inset, 1, 0x586182);
                if d > 0 {
                    card.rect(inset + 1, y, WIDTH * u - 2 * inset - 2, 1, BASE)
                }
            }
            if let Some(form) = &self.panel.import {
                return form.draw(&mut card);
            }
            if self.panel.credits {
                if self.gallery.picture(self.settings.index).imported() {
                    card.text(3, 1, tr("My picture"), ACCENT);
                    let pic = self.gallery.picture(self.settings.index);
                    if self.likes.uploaded_file(pic.sha256) {
                        card.text(3, 4, tr("Files sync to Quark when signed in"), FG);
                        card.text(3, 6, "/Robotou/喜欢的背景", FG);
                    } else {
                        card.text(3, 4, tr("Saved on this device only"), FG);
                        card.text(3, 6, tr("Not included in Quark backups"), FG);
                    }
                    card.text(3, 14, &format!("Esc  {}", tr("Back")), MUTED);
                    return;
                }
                return card.credits(
                    group,
                    self.settings
                        .index
                        .checked_sub(PICTURES.len())
                        .and_then(|i| self.gallery.items.get(i)),
                );
            }
            if self.panel.confirm {
                card.text(3, 4, tr("Clear all cached background images?"), FG);
                card.text(3, 6, tr("Previews and likes are kept."), MUTED);
                card.focus = if self.panel.yes { Clear } else { Close };
                card.button(Close, 6, 9, 15, tr("Cancel"));
                card.button(Clear, 25, 9, 15, tr("Clear"));
                return;
            }
            let s = self.settings;
            card.text(2, 0, tr("Workspace background"), FG);
            card.button(
                Toggle,
                24,
                0,
                9,
                if s.enabled { tr("Hide") } else { tr("Enable") },
            );
            card.button(Reset, 34, 0, 7, tr("Reset"));
            card.button(Close, 42, 0, 3, "×");
            for (i, thumb) in self.panel.thumbs.iter().enumerate() {
                let x = (thumb_left(self.panel.thumbs.len()) + i * STEP) * u;
                let y = 4 * u;
                if self.panel.indices[i] == s.index {
                    let border = if self.panel.focus == Picture {
                        0xe0d5ff
                    } else {
                        ACCENT
                    };
                    card.rect(x.saturating_sub(2), y - 2, THUMB * u + 4, 6 * u + 4, border);
                }
                for (row, pixels) in thumb.chunks_exact(THUMB * u).enumerate() {
                    for (col, pixel) in pixels.iter().enumerate() {
                        card.canvas
                            .pixel(left + x + col, top + y + row, *pixel, 255);
                    }
                }
            }
            let pic = self.gallery.picture(s.index);
            if visible.is_empty() {
                card.text(3, 3, tr("All hidden. Restore a picture."), MUTED);
            } else {
                card.text(
                    2,
                    5,
                    &format!(
                        "{}  {}×{}",
                        robotou_core::cells::cut(tr(pic.name), 15),
                        pic.size.0,
                        pic.size.1
                    ),
                    FG,
                );
            }
            let label = if self.save_failed {
                tr("Save failed")
            } else if self.clear_pending || matches!(self.work, Some(Work::Clear(_))) {
                tr("Clearing…")
            } else if let Some(ok) = self.clear_result {
                if ok {
                    tr("Cache cleared")
                } else {
                    tr("Clear failed")
                }
            } else if visible.is_empty() {
                ""
            } else if !s.enabled {
                tr("Off")
            } else if self.image.is_none() && self.loading() {
                tr("Loading…")
            } else {
                match self.origin {
                    Origin::Preview if self.offline() => tr("Offline · F5"),
                    Origin::Preview => tr("Preview · F5"),
                    Origin::Disk | Origin::Download => tr("Cached"),
                    Origin::Memory => tr("In memory"),
                }
            };
            card.text(30, 5, label, MUTED);
            if pic.imported() {
                let label = if self.likes.uploaded_file(pic.sha256) {
                    tr("My picture")
                } else {
                    tr("Saved on this device only")
                };
                card.text(2, 6, label, MUTED);
            } else {
                card.text(2, 6, catalog::SOURCES[group], MUTED);
            }
            if let Some(status) = self.backup.status(&pic, &self.likes) {
                card.text(15, 6, &robotou_core::cells::cut(status, 22), FG);
            }
            let count = if self.refreshing.is_some() {
                tr("Sync…").to_string()
            } else {
                format!("{}/{}", position.map_or(0, |p| p + 1), visible.len())
            };
            // Three digits on both sides need one more cell than the column has.
            let at = (WIDTH - 1).saturating_sub(robotou_core::cells::width(&count));
            card.text(at.min(39), 6, &count, MUTED);
            card.slider(Opacity, 7, tr("Opacity"), s.opacity, 100, "%");
            card.slider(Blur, 9, tr("Blur"), s.blur, 12, "px");
            card.button(
                Play,
                2,
                11,
                12,
                if s.enabled && s.playing {
                    tr("Pause")
                } else {
                    tr("Slideshow")
                },
            );
            let time = if s.seconds < 60 {
                format!("{} s", s.seconds)
            } else {
                format!("{} min", s.seconds / 60)
            };
            card.button(Interval, 15, 11, 12, &format!("< {time} >"));
            card.button(Previous, 29, 11, 7, "←");
            card.button(Next, 37, 11, 7, "→");
            if !visible.is_empty() {
                let count = self.likes.count(pic.sha256);
                card.button(Like, 2, 13, 15, &format!("{} {count}", tr("Like")));
                card.button(Dislike, 18, 13, 11, tr("Dislike"));
            }
            if can_restore {
                card.button(Undo, 30, 13, 14, tr("Restore last"));
            }
            card.rect(2 * u, 30 * u, (WIDTH - 4) * u, 1, 0x363e57);
            card.button(Upload, 2, 15, 9, tr("Upload"));
            card.button(Url, 12, 15, 9, tr("Add URL"));
            card.button(Clear, 22, 15, 12, tr("Clear cache"));
            card.button(Credits, 35, 15, 9, tr("Credits"));
            card.text(2, 16, tr("u · Upload files to Quark   n · URL   F5"), MUTED);
        };
        if u == usize::from(cell) {
            paint(painter)
        } else {
            painter.auxiliary(paint)
        }
    }
}

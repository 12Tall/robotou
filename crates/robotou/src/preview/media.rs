//! Desktop media tabs. Decode off the UI thread and use the editor's existing raster surface.
mod blocks;
mod player;
mod playlist;
mod process;
mod source;
use super::hosts::ReadFile;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use playlist::Entry;
pub(crate) use process::helper;
use process::{Action, Decoder, Frame, Status};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Paragraph, Widget, Wrap},
};
use robotou_core::{cells, graphics, t, Ctx, Handled, Pane, PaneKind, ScrollbarRegion};
use source::Loaded;
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver},
};

pub(super) fn supported(path: &Path) -> bool {
    source::format(path).is_some()
}

impl crate::app::App {
    pub(super) fn open_media(&mut self, path: PathBuf) -> Result<(), String> {
        self.focus_preview_editor(&path)?;
        if self
            .preview_editor_mut(self.focused_id())?
            .select_preview(&path)
        {
            return Ok(());
        }
        let mut pane = Media::new(path.clone(), false);
        if self.remote.workspace.is_some() {
            let generation = self.file_web.issue_document().id.0;
            let (permit, relative, platform) =
                self.issue_file_web_preview_permit(generation, &path)?;
            let scoped =
                robotou_core::scoped_fs::ScopedPath::parse(Path::new(relative.as_str()), platform)
                    .map_err(|_| t!("Cannot read this media file."))?;
            pane.remote = Some(std::sync::Arc::new(source::Remote {
                permit: std::sync::Arc::new(permit),
                scoped,
                platform,
            }));
        }
        pane.load(None);
        self.preview_editor_mut(self.focused_id())?
            .show_preview(path, Box::new(pane));
        Ok(())
    }
    pub(crate) fn open_stream(&mut self) -> Result<(), String> {
        if graphics::cell_size().is_none() {
            return Err(t!("Open media streams in the desktop app."));
        }
        // The tab identity and command history must not contain the URL or its query.
        let path = PathBuf::from(t!("Media stream"));
        self.focus_preview_editor(&path)?;
        let editor = self.preview_editor_mut(self.focused_id())?;
        if !editor.select_preview(&path) {
            editor.show_preview(path.clone(), Box::new(Media::new(path, true)));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Button {
    Control(Action),
    Back,
    Choose(usize),
    Connect,
    Retry,
    Fullscreen,
    Continuous,
}
struct Media {
    path: PathBuf,
    remote: Option<std::sync::Arc<source::Remote>>,
    stream: bool,
    input: String,
    load: Option<Receiver<Result<Loaded, String>>>,
    entries: Vec<Entry>,
    selected: usize,
    decoder: Option<Decoder>,
    frame: Option<Frame>,
    status: Status,
    error: Option<String>,
    suspended: Option<source::Track>,
    hidden: Option<std::time::Instant>,
    visible: bool,
    size: (u32, u32),
    buttons: Vec<(Rect, Button)>,
    seek: Option<Rect>,
    fullscreen: bool,
    continuous: bool,
    start_playing: bool,
    dragging: bool,
}

fn clock(seconds: f64) -> String {
    let s = seconds.max(0.) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}
fn label(entry: &Entry) -> String {
    let name = url::Url::parse(&entry.source)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| entry.source.clone());
    if entry.title.is_empty() {
        name
    } else {
        format!("{} · {}", entry.title, name)
    }
}
fn screen_size(body: Rect) -> (u32, u32) {
    let (cw, ch) = graphics::cell_size().unwrap_or((9, 18));
    let w = f64::from(body.width) * f64::from(cw);
    let h = f64::from(body.height) * f64::from(ch);
    let scale = (1920. / w.max(1.)).min(1080. / h.max(1.)).min(1.);
    (
        (w * scale).round().max(1.) as u32,
        (h * scale).round().max(1.) as u32,
    )
}
fn text(buf: &mut Buffer, area: Rect, s: &str, color: Color) {
    if !area.is_empty() {
        buf.set_stringn(
            area.x,
            area.y,
            s,
            area.width as usize,
            Style::default().fg(color),
        );
    }
}
impl Media {
    fn new(path: PathBuf, stream: bool) -> Self {
        Self {
            path,
            remote: None,
            stream,
            input: String::new(),
            load: None,
            entries: vec![],
            selected: 0,
            decoder: None,
            frame: None,
            status: Status::default(),
            error: None,
            suspended: None,
            hidden: None,
            visible: true,
            size: (640, 360),
            buttons: vec![],
            seek: None,
            fullscreen: false,
            continuous: false,
            start_playing: false,
            dragging: false,
        }
    }
    fn reset(&mut self) {
        self.start_playing = false;
        self.fullscreen = false;
        self.decoder = None;
        self.suspended = None;
        self.frame = None;
        self.status = Status {
            paused: true,
            ..Status::default()
        };
        self.load = None;
        self.error = None;
        self.seek = None;
        self.dragging = false;
        self.buttons.clear();
    }
    fn load(&mut self, entry: Option<String>) {
        if self.load.is_some() {
            return;
        }
        self.reset();
        let path = self.path.clone();
        let remote = self.remote.clone();
        let (tx, rx) = mpsc::channel();
        self.load = Some(rx);
        std::thread::spawn(move || {
            let result = if let Some(remote) = remote {
                remote.load(&path, entry.as_deref())
            } else if let Some(name) = entry {
                source::entry(&path, &name)
            } else {
                source::load(&path, None, None)
            };
            let _ = tx.send(result);
        });
    }
    fn loaded(&mut self, result: Result<Loaded, String>) {
        self.load = None;
        match result {
            Ok(Loaded::Entries(entries)) => {
                self.entries = entries;
                self.selected = 0;
            }
            Ok(Loaded::Track(track)) => match Decoder::start(track) {
                Ok(decoder) => self.decoder = Some(decoder),
                Err(_) => self.error = Some(t!("Cannot start the media decoder.")),
            },
            Err(e) => self.error = Some(e),
        }
    }
    fn act(&mut self, button: Button, ctx: &mut Ctx) {
        match button {
            Button::Back
                if self.decoder.is_some() || self.error.is_some() || self.load.is_some() =>
            {
                if !self.entries.is_empty() || self.stream {
                    self.reset();
                } else {
                    ctx.run("editor.close_tab", vec![]);
                }
            }
            Button::Back => ctx.run("editor.close_tab", vec![]),
            Button::Retry => {
                if self.stream {
                    self.act(Button::Connect, ctx);
                } else if self.entries.is_empty() {
                    self.load(None);
                } else {
                    self.act(Button::Choose(self.selected), ctx);
                }
            }
            Button::Connect => {
                self.reset();
                self.loaded(source::network(&self.input).map(Loaded::Track));
            }
            Button::Choose(i) => {
                if let Some(entry) = self.entries.get(i) {
                    self.selected = i;
                    self.load(Some(entry.source.clone()));
                }
            }
            Button::Fullscreen => self.fullscreen = !self.fullscreen,
            Button::Continuous => self.continuous = !self.continuous,
            Button::Control(action) => {
                if let Some(d) = self.decoder.as_mut() {
                    d.queue(action);
                }
            }
        }
    }
    fn advance(&mut self) -> bool {
        if !self.visible || !self.continuous || self.stream {
            return false;
        }
        let Some(next) = self.entries.get(self.selected + 1) else {
            return false;
        };
        // Channel lists are never authority to connect to a new network origin.
        if next.source.contains("://") {
            return false;
        }
        let name = next.source.clone();
        self.selected += 1;
        let fullscreen = self.fullscreen;
        self.load(Some(name));
        self.fullscreen = fullscreen;
        self.start_playing = true;
        true
    }
    fn form(&self) -> bool {
        self.stream && self.decoder.is_none()
    }
    fn list(&self) -> bool {
        !self.entries.is_empty()
            && self.decoder.is_none()
            && self.load.is_none()
            && self.error.is_none()
    }
    fn paste(&mut self, value: &str) {
        if value.trim().len() <= 2048
            && !value.trim().chars().any(char::is_control)
            && !value
                .trim()
                .split(['?', '#'])
                .next()
                .is_some_and(|s| s.contains('@'))
        {
            self.input = value.trim().to_owned();
            self.error = None;
        } else {
            self.error = Some(t!("Enter one HTTP or HTTPS media URL."));
        }
    }
    fn button(&mut self, buf: &mut Buffer, area: Rect, x: u16, label: &str, button: Button) -> u16 {
        let width = (cells::width(label) + 2) as u16;
        if area.height == 0 || x.saturating_add(width) > area.right() {
            return x;
        }
        let rect = Rect::new(x, area.y, width, 1);
        buf.set_string(
            x,
            area.y,
            format!(" {label} "),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        );
        self.buttons.push((rect, button));
        x + width + 1
    }
    fn controls(&mut self, buf: &mut Buffer, area: Rect) {
        let s = self.status;
        let row = Rect::new(area.x, area.bottom() - 1, area.width, 1);
        let play = if s.ended {
            "↻"
        } else if s.paused {
            "▶"
        } else {
            "Ⅱ"
        };
        let mut x = self.button(buf, row, row.x, play, Button::Control(Action::Toggle));
        let span = if s.duration > 0. {
            format!("{} / {} ", clock(s.position), clock(s.duration))
        } else {
            format!("{} ", clock(s.position))
        };
        if x + span.len() as u16 + 6 < row.right() {
            text(
                buf,
                Rect::new(x, row.y, row.right() - x, 1),
                &span,
                Color::White,
            );
            x += span.len() as u16;
        }
        if s.seekable && row.width >= 47 {
            x = self.button(buf, row, x, "−5s", Button::Control(Action::Seek(-5)));
            x = self.button(buf, row, x, "+5s", Button::Control(Action::Seek(5)));
        }
        let volume = if s.muted {
            t!("Muted")
        } else {
            format!("{}%", s.volume)
        };
        x = self.button(buf, row, x, &volume, Button::Control(Action::Mute));
        x = self.button(buf, row, x, "−", Button::Control(Action::Volume(-5)));
        x = self.button(buf, row, x, "+", Button::Control(Action::Volume(5)));
        if self.stream || !self.entries.is_empty() {
            self.button(buf, row, x, &t!("Back"), Button::Back);
        }
        if area.height >= 5 {
            let extra = Rect::new(area.x, area.bottom() - 3, area.width, 1);
            let mut x = self.button(buf, extra, extra.x, "⛶", Button::Fullscreen);
            x = self.button(buf, extra, x, "−", Button::Control(Action::Speed(-1)));
            x = self.button(
                buf,
                extra,
                x,
                &format!("{}×", s.speed.max(0.25)),
                Button::Control(Action::Speed(0)),
            );
            x = self.button(buf, extra, x, "+", Button::Control(Action::Speed(1)));
            x = self.button(
                buf,
                extra,
                x,
                &format!("{} {}", t!("Audio track"), s.aid),
                Button::Control(Action::Audio),
            );
            x = self.button(
                buf,
                extra,
                x,
                &format!("{} {}", t!("Subtitles"), s.sid),
                Button::Control(Action::Subtitles),
            );
            if !self.entries.is_empty() {
                let name = if self.continuous {
                    t!("Continuous on")
                } else {
                    t!("Continuous off")
                };
                self.button(buf, extra, x, &name, Button::Continuous);
            }
        }
        let y = area.bottom() - 2;
        if s.seekable && s.duration > 0. {
            let bar = Rect::new(area.x, y, area.width, 1);
            self.seek = Some(Rect::new(0, y - area.y, area.width, 1));
            let at = ((s.position / s.duration).clamp(0., 1.) * f64::from(area.width - 1)).round()
                as usize;
            text(
                buf,
                bar,
                &format!(
                    "{}●{}",
                    "━".repeat(at),
                    "─".repeat(area.width as usize - at - 1)
                ),
                Color::Cyan,
            );
        } else if s.audio || s.video {
            text(
                buf,
                Rect::new(area.x, y, area.width, 1),
                &t!("Live or non-seekable stream"),
                Color::Yellow,
            );
        }
    }
}
impl Drop for Media {
    fn drop(&mut self) {
        if let Some(remote) = self.remote.as_ref() {
            remote.permit.revoke();
        }
    }
}
impl Pane for Media {
    fn kind(&self) -> PaneKind {
        PaneKind::Preview
    }
    fn title(&self) -> String {
        self.path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .chars()
            .filter(|c| !c.is_control())
            .collect()
    }
    fn open_file_paths(&self) -> Vec<PathBuf> {
        if self.stream {
            vec![]
        } else {
            vec![self.path.clone()]
        }
    }
    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        _focused: bool,
        _scrollbars: &mut Vec<ScrollbarRegion>,
    ) {
        self.buttons.clear();
        self.seek = None;
        if area.width < 2 || area.height < 4 {
            return;
        }
        let row = |y: u16| Rect::new(area.x, area.y + y, area.width, 1);
        if self.form() {
            text(
                buf,
                row(0),
                &t!("Enter one HTTP or HTTPS media URL."),
                Color::Cyan,
            );
            let shown = self
                .input
                .split(['?', '#'])
                .next()
                .filter(|s| !s.contains('@'))
                .unwrap_or_default();
            let suffix = if shown.len() != self.input.len() {
                "?•••"
            } else {
                ""
            };
            text(buf, row(1), &format!("› {shown}{suffix}▏"), Color::White);
            self.button(buf, row(2), area.x, &t!("Connect"), Button::Connect);
            text(
                buf,
                row(3),
                self.error
                    .as_deref()
                    .unwrap_or(&t!("Paste URL · Enter to connect · Esc to close")),
                Color::Yellow,
            );
        } else if let Some(err) = self.error.clone() {
            Paragraph::new(err)
                .wrap(Wrap { trim: true })
                .style(Style::default().fg(Color::Yellow))
                .render(Rect::new(area.x, area.y, area.width, area.height - 1), buf);
            self.button(
                buf,
                row(area.height - 1),
                area.x,
                &t!("Retry"),
                Button::Retry,
            );
        } else if self.list() {
            text(
                buf,
                row(0),
                &format!(
                    "{}   {}/{}",
                    t!("Playlist"),
                    self.selected + 1,
                    self.entries.len()
                ),
                Color::Cyan,
            );
            let page = usize::from(area.height - 2);
            let start = self.selected / page * page;
            for (i, entry) in self.entries.iter().enumerate().skip(start).take(page) {
                let line = row(1 + (i - start) as u16);
                let mark = if i == self.selected { "›" } else { " " };
                text(
                    buf,
                    line,
                    &format!("{mark} {}  {}", i + 1, label(entry)),
                    if i == self.selected {
                        Color::LightGreen
                    } else {
                        Color::White
                    },
                );
                self.buttons.push((line, Button::Choose(i)));
            }
            text(
                buf,
                row(area.height - 1),
                &t!("↑↓ select · Enter to open · Esc to close"),
                Color::Cyan,
            );
        } else if self.decoder.is_some() {
            let body = Rect::new(
                area.x,
                area.y,
                area.width,
                area.height - if area.height >= 5 { 3 } else { 2 },
            );
            self.size = screen_size(body);
            if let Some(frame) = &self.frame {
                graphics::image(body, frame.size.0, frame.size.1, frame.rgba.clone());
            } else if self.status.audio {
                text(
                    buf,
                    row(body.height / 2),
                    &format!("♫  {}", self.title()),
                    Color::Cyan,
                );
            } else {
                text(buf, row(0), &t!("Loading media…"), Color::Cyan);
            }
            self.controls(buf, area);
        } else {
            text(buf, row(0), &t!("Loading media…"), Color::Cyan);
        }
        for (rect, _) in &mut self.buttons {
            rect.x -= area.x;
            rect.y -= area.y;
        }
    }
    fn fullscreen_preview(&self) -> bool {
        self.fullscreen && self.error.is_none()
    }
    fn set_preview_visible(&mut self, visible: bool) {
        if visible {
            self.hidden = None;
        }
        if self.visible && !visible {
            self.start_playing = false;
            self.fullscreen = false;
            self.hidden = Some(std::time::Instant::now());
            self.dragging = false;
            if let Some(player) = &mut self.decoder {
                player.queue(Action::Pause);
            }
        }
        self.visible = visible;
    }
    fn tick(&mut self) -> bool {
        if let Some(rx) = &self.load {
            match rx.try_recv() {
                Ok(result) => {
                    self.loaded(result);
                    return true;
                }
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(_) => {
                    self.loaded(Err(t!("Cannot read this media file.")));
                    return true;
                }
            }
        }
        if !self.visible {
            if self
                .hidden
                .is_some_and(|at| at.elapsed() >= std::time::Duration::from_secs(10))
            {
                if let Some(decoder) = self.decoder.take() {
                    self.suspended = Some(decoder.release());
                    self.frame = None;
                }
                return false;
            }
        } else if let Some(track) = self.suspended.take() {
            self.loaded(Ok(Loaded::Track(track)));
            if self.status.seekable && self.status.duration > 0. {
                if let Some(d) = &mut self.decoder {
                    d.queue(Action::Resume(self.status.position));
                }
            }
            return true;
        }
        let Some(d) = &mut self.decoder else {
            return false;
        };
        match d.tick(self.size, self.visible) {
            Ok(Some((s, frame))) => {
                let changed = s != self.status || frame.is_some();
                if self.start_playing && self.visible && (s.video || s.audio) {
                    self.start_playing = false;
                    d.queue(Action::Play);
                }
                let advance = s.ended && !self.status.ended && !self.status.paused;
                if advance && self.advance() {
                    return true;
                }
                self.status = s;
                if frame.is_some() {
                    self.frame = frame;
                }
                changed
            }
            Ok(None) => false,
            Err(message) => {
                self.reset();
                self.error = Some(message);
                true
            }
        }
    }
    fn wants_esc(&self) -> bool {
        true
    }
    fn esc_hint(&self) -> String {
        if self.fullscreen || self.decoder.is_some() && (self.stream || !self.entries.is_empty()) {
            t!("Back")
        } else {
            t!("Close")
        }
    }
    fn popup_paste(&mut self, text: &str, _ctx: &mut Ctx) -> Handled {
        if self.form() {
            self.paste(text);
        }
        Handled::Yes
    }
    fn popup_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if self.form() {
            self.handle_key(key, ctx)
        } else {
            Handled::No
        }
    }
    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key.kind == KeyEventKind::Release {
            return Handled::No;
        }
        if key.modifiers == KeyModifiers::CONTROL && self.form() && key.code == KeyCode::Char('v') {
            if let Some(s) = robotou_core::clipboard::Clipboard::new().get() {
                self.paste(&s);
            }
            return Handled::Yes;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
        {
            return Handled::No;
        }
        if key.kind == KeyEventKind::Repeat
            && matches!(
                key.code,
                KeyCode::Esc
                    | KeyCode::Enter
                    | KeyCode::Char(
                        ' ' | 'f' | 'F' | 'a' | 'A' | 's' | 'S' | 'c' | 'C' | 'm' | 'M'
                    )
            )
            && (!self.form() || matches!(key.code, KeyCode::Esc | KeyCode::Enter))
        {
            return Handled::Yes;
        }
        let button = match key.code {
            KeyCode::Esc if self.fullscreen => Button::Fullscreen,
            KeyCode::Esc => Button::Back,
            KeyCode::F(5) => Button::Retry,
            KeyCode::Enter if self.form() => Button::Connect,
            KeyCode::Backspace if self.form() => {
                self.input.pop();
                self.error = None;
                return Handled::Yes;
            }
            KeyCode::Char(c) if self.form() => {
                if !c.is_control() && self.input.len() + c.len_utf8() <= 2048 {
                    self.input.push(c);
                    self.error = None;
                }
                return Handled::Yes;
            }
            KeyCode::Enter if self.error.is_some() => Button::Retry,
            KeyCode::Enter if self.list() => Button::Choose(self.selected),
            KeyCode::Up if self.list() => {
                self.selected = self.selected.saturating_sub(1);
                return Handled::Yes;
            }
            KeyCode::Down if self.list() => {
                self.selected = (self.selected + 1).min(self.entries.len() - 1);
                return Handled::Yes;
            }
            KeyCode::Char(' ') | KeyCode::Enter => Button::Control(Action::Toggle),
            KeyCode::Char('f' | 'F') if self.decoder.is_some() => Button::Fullscreen,
            KeyCode::Char('a' | 'A') if self.decoder.is_some() => Button::Control(Action::Audio),
            KeyCode::Char('s' | 'S') if self.decoder.is_some() => {
                Button::Control(Action::Subtitles)
            }
            KeyCode::Char('c' | 'C') if !self.entries.is_empty() => Button::Continuous,
            KeyCode::Char('+' | '=') => Button::Control(Action::Speed(1)),
            KeyCode::Char('-') => Button::Control(Action::Speed(-1)),
            KeyCode::Char('0') => Button::Control(Action::Speed(0)),
            KeyCode::Char('m' | 'M') => Button::Control(Action::Mute),
            KeyCode::Left if self.status.seekable => Button::Control(Action::Seek(-5)),
            KeyCode::Right if self.status.seekable => Button::Control(Action::Seek(5)),
            KeyCode::Up => Button::Control(Action::Volume(5)),
            KeyCode::Down => Button::Control(Action::Volume(-5)),
            _ => return Handled::No,
        };
        self.act(button, ctx);
        Handled::Yes
    }
    fn handle_mouse(&mut self, event: MouseEvent, ctx: &mut Ctx) -> Handled {
        use MouseEventKind::*;
        let x = event.column;
        let y = event.row;
        match event.kind {
            Down(MouseButton::Left) => {
                if let Some((_, b)) = self
                    .buttons
                    .iter()
                    .find(|(r, _)| r.contains((x, y).into()))
                    .copied()
                {
                    self.act(b, ctx);
                    return Handled::Yes;
                }
                self.dragging = self.seek.is_some_and(|r| r.y == y);
            }
            Drag(MouseButton::Left) if self.dragging => {}
            Up(MouseButton::Left) => {
                self.dragging = false;
                return Handled::Yes;
            }
            ScrollUp | ScrollDown => {
                let code = if event.kind == ScrollUp {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                };
                return self.handle_key(KeyEvent::new(code, KeyModifiers::NONE), ctx);
            }
            _ => return Handled::No,
        }
        if let Some(r) = self.seek.filter(|_| self.dragging) {
            let pct = (u32::from(x) * 100 / u32::from((r.width - 1).max(1))).min(100);
            self.act(Button::Control(Action::Percent(pct as u8)), ctx);
        }
        Handled::Yes
    }
    fn hints(&self) -> Vec<(String, String)> {
        if self.form() {
            return vec![("Enter".into(), t!("Connect")), ("Esc".into(), t!("Close"))];
        }
        if self.list() {
            return vec![("Enter".into(), t!("Open")), ("Esc".into(), t!("Close"))];
        }
        let mut hints = vec![
            ("Space".into(), t!("Play or pause")),
            ("← →".into(), t!("Seek five seconds")),
            ("↑ ↓".into(), t!("Volume")),
            ("M".into(), t!("Mute")),
            ("F".into(), t!("Fullscreen")),
            ("− + 0".into(), t!("Playback speed")),
            ("A".into(), t!("Audio track")),
            ("S".into(), t!("Subtitles")),
            ("F5".into(), t!("Reload")),
        ];
        if !self.entries.is_empty() {
            hints.push((
                "C".into(),
                if self.continuous {
                    t!("Continuous on")
                } else {
                    t!("Continuous off")
                },
            ));
        }
        hints
    }
}

#[cfg(test)]
mod tests;

//! The pixel view: the page as Chromium draws it, streamed into the pane as an image (Kitty,
//! iTerm2 or sixel graphics where the terminal has them, coloured half blocks elsewhere), with
//! clicks, the wheel and typing sent to the page.

use std::io::IsTerminal;
use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Rect, Size};
use ratatui::style::{Color, Style};
use ratatui::widgets::Widget;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::Protocol;
use ratatui_image::{Image, Resize};

use crate::chromium::Page;

/// The narrowest page width, in pixels: narrower and sites switch to their phone layout.
const MIN_WIDTH: u32 = 1024;

/// How images are shown, from `[browser] graphics`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Graphics {
    /// Worked out from the environment: see [`detect`].
    #[default]
    Auto,
    Kitty,
    Sixel,
    Iterm2,
    Halfblocks,
}

impl Graphics {
    /// Reads `auto`, `kitty`, `sixel`, `iterm2` or `halfblocks`.
    pub fn parse(text: &str) -> Option<Graphics> {
        Some(match text {
            "auto" => Graphics::Auto,
            "kitty" => Graphics::Kitty,
            "sixel" => Graphics::Sixel,
            "iterm2" => Graphics::Iterm2,
            "halfblocks" => Graphics::Halfblocks,
            _ => return None,
        })
    }
}

/// The image protocol the terminal has, from what it says about itself in the environment
/// (`env` reads a variable). The terminal is never asked with escape sequences: a terminal that
/// does not answer would leave a reader on stdin that steals the next key. Inside tmux, and for
/// terminals not known here, `None`: half blocks.
pub fn detect(env: impl Fn(&str) -> Option<String>) -> Option<ProtocolType> {
    let has = |name: &str| env(name).is_some_and(|v| !v.is_empty());
    let term = env("TERM").unwrap_or_default();
    let program = env("TERM_PROGRAM").unwrap_or_default();
    // tmux passes images through only when set up for it: half blocks always work.
    if has("TMUX") || term.starts_with("tmux") || term.starts_with("screen") {
        return None;
    }
    if has("KITTY_WINDOW_ID")
        || term == "xterm-kitty"
        || term == "xterm-ghostty"
        || program == "ghostty"
        || program == "WezTerm"
    {
        return Some(ProtocolType::Kitty);
    }
    if program == "iTerm.app" || has("ITERM_SESSION_ID") {
        return Some(ProtocolType::Iterm2);
    }
    if has("WT_SESSION")
        || term.starts_with("foot")
        || term.starts_with("mlterm")
        || term.starts_with("contour")
        || has("KONSOLE_VERSION")
    {
        return Some(ProtocolType::Sixel);
    }
    None
}

/// The size of a character cell in pixels, from the window size the terminal reports; for
/// Windows Terminal, which reports none, a small guess (an image a little small beats one that
/// spills over its neighbours).
fn cell_pixels(windows_terminal: bool) -> Option<(u16, u16)> {
    if let Ok(size) = ratatui::crossterm::terminal::window_size() {
        if size.width > 0 && size.height > 0 && size.columns > 0 && size.rows > 0 {
            return Some((size.width / size.columns, size.height / size.rows));
        }
    }
    windows_terminal.then_some((8, 16))
}

/// How to show images here: `choice` from the settings, or worked out from the environment.
/// Falls back to half blocks when the cell size in pixels is not known.
fn picker(choice: Graphics) -> Picker {
    let protocol = match choice {
        Graphics::Auto => detect(|name| std::env::var(name).ok()),
        Graphics::Kitty => Some(ProtocolType::Kitty),
        Graphics::Sixel => Some(ProtocolType::Sixel),
        Graphics::Iterm2 => Some(ProtocolType::Iterm2),
        Graphics::Halfblocks => None,
    };
    let interactive = std::io::stdout().is_terminal();
    let cell = cell_pixels(std::env::var_os("WT_SESSION").is_some());
    match (protocol, cell, interactive) {
        (Some(protocol), Some(cell), true) => {
            // The only way to set the protocol without asking the terminal (see `detect`).
            #[allow(deprecated)]
            let mut picker = Picker::from_fontsize(cell.into());
            picker.set_protocol_type(protocol);
            picker
        }
        _ => Picker::halfblocks(),
    }
}

/// The name of how images are shown, for the status line.
fn protocol_name(protocol: ProtocolType) -> &'static str {
    match protocol {
        ProtocolType::Halfblocks => "half blocks",
        ProtocolType::Sixel => "sixel",
        ProtocolType::Kitty => "kitty graphics",
        ProtocolType::Iterm2 => "iTerm2 images",
    }
}

/// The pixel view of a pane: the Chromium tab, and the image last made from its frames.
pub(super) struct PixelView {
    page: Arc<Page>,
    picker: Picker,
    /// The pane area the frames are streamed for, and the page size in pixels for it.
    area: Rect,
    viewport: (u32, u32),
    /// The frame shown, and its image for the terminal.
    shown: u64,
    image: Option<Protocol>,
}

impl PixelView {
    pub(super) fn new(page: Arc<Page>, graphics: Graphics) -> PixelView {
        PixelView {
            page,
            picker: picker(graphics),
            area: Rect::default(),
            viewport: (0, 0),
            shown: 0,
            image: None,
        }
    }

    pub(super) fn page(&self) -> &Arc<Page> {
        &self.page
    }

    /// How images are shown here, for the status line.
    pub(super) fn method(&self) -> &'static str {
        protocol_name(self.picker.protocol_type())
    }

    /// Whether a frame has been drawn yet.
    #[cfg(test)]
    pub(super) fn shown_any(&self) -> bool {
        self.image.is_some()
    }

    /// Whether a frame came that is not on screen yet.
    pub(super) fn has_new_frame(&self) -> bool {
        self.page.frame_seq() != self.shown
    }

    /// Draws the page into `area`: the newest frame, scaled to fit. Streams frames sized for
    /// `area` from the first draw on, and again when it changes size.
    pub(super) fn render(&mut self, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        if area != self.area {
            let font = self.picker.font_size();
            let width = u32::from(area.width) * u32::from(font.width.max(1));
            let height = u32::from(area.height) * u32::from(font.height.max(1));
            // Keep the pane's shape, at least desktop-wide.
            let scale = (f64::from(MIN_WIDTH) / f64::from(width)).max(1.0);
            self.viewport = (
                (f64::from(width) * scale).round() as u32,
                (f64::from(height) * scale).round() as u32,
            );
            self.page.start_frames(self.viewport.0, self.viewport.1);
            self.area = area;
            self.image = None;
        }
        if let Some(frame) = self.page.frame() {
            if let Ok(decoded) = image::load_from_memory(&frame.data) {
                let size = Size::new(area.width, area.height);
                if let Ok(made) = self.picker.new_protocol(decoded, size, Resize::Fit(None)) {
                    self.image = Some(made);
                }
            }
            self.shown = frame.seq;
        }
        match &self.image {
            Some(image) => Image::new(image).render(area, buf),
            None => {
                let style = Style::default().fg(Color::DarkGray);
                buf.set_string(area.x + 1, area.y, "loading the page in Chromium…", style);
            }
        }
    }

    /// The page pixel under the cell (`column`, `row`) of the page area, when it is on it.
    fn pixel(&self, column: u16, row: u16) -> Option<(f64, f64)> {
        let area = self.area;
        if column >= area.width || row >= area.height {
            return None;
        }
        let x = (f64::from(column) + 0.5) * f64::from(self.viewport.0) / f64::from(area.width);
        let y = (f64::from(row) + 0.5) * f64::from(self.viewport.1) / f64::from(area.height);
        Some((x, y))
    }

    /// Sends a click or the wheel at (`column`, `row`) of the page area to the page. False
    /// when it was not over the page.
    pub(super) fn mouse(&self, ev: MouseEvent, column: u16, row: u16) -> bool {
        let Some((x, y)) = self.pixel(column, row) else {
            return false;
        };
        match ev.kind {
            MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left) => {
                self.page.click(x, y)
            }
            MouseEventKind::ScrollDown => self.page.wheel(x, y, 120.0),
            MouseEventKind::ScrollUp => self.page.wheel(x, y, -120.0),
            _ => return false,
        }
        true
    }

    /// Sends a key to the page: text is typed, the named keys pressed. False for keys the page
    /// does not take (the pane's own, with Ctrl or Alt).
    pub(super) fn key(&self, key: KeyEvent) -> bool {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        let name = match key.code {
            KeyCode::Char(c) => {
                self.page.type_text(&c.to_string());
                return true;
            }
            KeyCode::Enter => "Enter",
            KeyCode::Backspace => "Backspace",
            KeyCode::Tab | KeyCode::BackTab => "Tab",
            KeyCode::Esc => "Escape",
            KeyCode::Delete => "Delete",
            KeyCode::Up => "ArrowUp",
            KeyCode::Down => "ArrowDown",
            KeyCode::Left => "ArrowLeft",
            KeyCode::Right => "ArrowRight",
            KeyCode::PageUp => "PageUp",
            KeyCode::PageDown => "PageDown",
            KeyCode::Home => "Home",
            KeyCode::End => "End",
            _ => return false,
        };
        self.page.press(name, shift || key.code == KeyCode::BackTab)
    }
}

impl Drop for PixelView {
    fn drop(&mut self) {
        self.page.stop_frames();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect_with(vars: &[(&str, &str)]) -> Option<ProtocolType> {
        detect(|name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn the_protocol_comes_from_the_environment() {
        assert_eq!(
            detect_with(&[("TERM", "xterm-kitty")]),
            Some(ProtocolType::Kitty)
        );
        assert_eq!(
            detect_with(&[("TERM_PROGRAM", "WezTerm")]),
            Some(ProtocolType::Kitty)
        );
        assert_eq!(
            detect_with(&[("TERM_PROGRAM", "ghostty")]),
            Some(ProtocolType::Kitty)
        );
        assert_eq!(
            detect_with(&[("TERM_PROGRAM", "iTerm.app")]),
            Some(ProtocolType::Iterm2)
        );
        assert_eq!(
            detect_with(&[("WT_SESSION", "x")]),
            Some(ProtocolType::Sixel)
        );
        assert_eq!(detect_with(&[("TERM", "foot")]), Some(ProtocolType::Sixel));
        // Unknown terminals and tmux: half blocks.
        assert_eq!(detect_with(&[("TERM", "xterm-256color")]), None);
        assert_eq!(
            detect_with(&[("TERM", "xterm-kitty"), ("TMUX", "/tmp/tmux-1/default,1,0")]),
            None
        );
    }

    #[test]
    fn graphics_settings_parse() {
        assert_eq!(Graphics::parse("sixel"), Some(Graphics::Sixel));
        assert_eq!(Graphics::parse("auto"), Some(Graphics::Auto));
        assert_eq!(Graphics::parse("png"), None);
    }

    #[test]
    fn every_protocol_has_a_name() {
        for protocol in [
            ProtocolType::Halfblocks,
            ProtocolType::Sixel,
            ProtocolType::Kitty,
            ProtocolType::Iterm2,
        ] {
            assert!(!protocol_name(protocol).is_empty());
        }
    }
}

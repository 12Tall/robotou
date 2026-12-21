//! The front end, not a PTY child, owns the terminal image layer.
use base64::{engine::general_purpose::STANDARD, Engine};
use image::RgbImage;
use ratatui::layout::Rect;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::io::{self, Write};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Protocol {
    #[default]
    Text,
    Kitty,
    KittyTmux,
    Iterm,
    Sixel,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Display {
    pub protocol: Protocol,
    pub cell: (u16, u16),
}

impl Display {
    pub fn detect() -> Self {
        let env = |key: &str| std::env::var(key).unwrap_or_default().to_lowercase();
        let term = env("TERM");
        let app = env("TERM_PROGRAM");
        let protocol = match env("ROBOTOU_IMAGE_PROTOCOL").as_str() {
            "text" => Protocol::Text,
            _ if !env("STY").is_empty() => Protocol::Text,
            preference if !env("TMUX").is_empty() => {
                if matches!(preference, "" | "kitty" | "auto") && tmux_graphics() {
                    Protocol::KittyTmux
                } else {
                    Protocol::Text
                }
            }
            _ if term.starts_with("screen") || term.starts_with("tmux") => Protocol::Text,
            "kitty" => Protocol::Kitty,
            "iterm2" => Protocol::Iterm,
            "sixel" => Protocol::Sixel,
            _ if term.contains("kitty")
                || term == "xterm-ghostty"
                || matches!(app.as_str(), "wezterm" | "ghostty")
                || !env("KITTY_WINDOW_ID").is_empty() =>
            {
                Protocol::Kitty
            }
            _ if app == "iterm.app" => Protocol::Iterm,
            _ if term.contains("sixel") || term == "foot" => Protocol::Sixel,
            _ => Protocol::Text,
        };
        let Ok(s) = crossterm::terminal::window_size() else {
            return Self::default();
        };
        if s.columns == 0 || s.rows == 0 {
            return Self::default();
        }
        let cell = (s.width / s.columns, s.height / s.rows);
        if cell.0 == 0 || cell.1 == 0 {
            return Self::default();
        }
        Self { protocol, cell }
    }
    pub fn pixels(self, area: Rect) -> (u32, u32) {
        let (cw, ch) = if self.protocol == Protocol::Text {
            (1, 2)
        } else {
            self.cell
        };
        let w = u32::from(area.width) * u32::from(cw);
        let h = u32::from(area.height) * u32::from(ch);
        let factor = (robotou_server::pixels::MAX_VIEW as f64 / (w as f64 * h as f64))
            .sqrt()
            .min(1.);
        (
            ((w as f64 * factor) as u32).clamp(1, 8192),
            ((h as f64 * factor) as u32).clamp(1, 8192),
        )
    }
    pub fn name(self) -> &'static str {
        match self.protocol {
            Protocol::Text => robotou_core::i18n::tr("Text preview"),
            Protocol::Kitty => "Kitty",
            Protocol::KittyTmux => "Kitty / tmux",
            Protocol::Iterm => "iTerm2",
            Protocol::Sixel => "SIXEL",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Placement {
    pub id: u64,
    pub protocol: Protocol,
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
    pub width: u32,
    pub height: u32,
}
#[derive(Clone)]
pub(crate) struct Paint {
    pub placement: Placement,
    pub data: Arc<str>,
}

pub fn encode(protocol: Protocol, rgb: &RgbImage) -> io::Result<Arc<str>> {
    match protocol {
        Protocol::Text => Ok(Arc::from("")),
        Protocol::Sixel => Ok(Arc::from(sixel(rgb)?)),
        _ => Ok(Arc::from(
            STANDARD.encode(robotou_server::pixels::png(rgb)?),
        )),
    }
}

// Fixed 64-color palette. Encode six scanlines at a time, reusing one band.
fn sixel(rgb: &RgbImage) -> io::Result<String> {
    let w = rgb.width() as usize;
    let mut data = format!("\"1;1;{};{}", w, rgb.height());
    for n in 0..64 {
        let pct = |v: usize| (v % 4) * 100 / 3;
        write!(data, "#{n};2;{};{};{}", pct(n >> 4), pct(n >> 2), pct(n)).unwrap();
    }
    let mut band = vec![0u8; 64 * w];
    for y in (0..rgb.height()).step_by(6) {
        if y > 0 {
            data.push('-');
        }
        band.fill(0);
        for dy in 0..6.min(rgb.height() - y) {
            for x in 0..w {
                let [r, g, b] = rgb[(x as u32, y + dy)].0;
                let n = (r >> 6) << 4 | (g >> 6) << 2 | (b >> 6);
                band[usize::from(n) * w + x] |= 1 << dy;
            }
        }
        for (color, row) in band.chunks_exact(w).enumerate() {
            let Some(last) = row.iter().rposition(|&v| v != 0) else {
                continue;
            };
            write!(data, "$#{color}").unwrap();
            let mut at = 0;
            while at <= last {
                let v = row[at];
                let run = row[at..=last]
                    .iter()
                    .take(255)
                    .take_while(|&&b| b == v)
                    .count();
                let ch = (63 + v) as char;
                if run >= 4 {
                    write!(data, "!{run}{ch}").unwrap();
                } else {
                    data.extend(std::iter::repeat_n(ch, run));
                }
                at += run;
            }
        }
        if data.len() > 48 << 20 {
            return Err(io::Error::other("SIXEL output too large"));
        }
    }
    Ok(data)
}

// Only pass through to one visible, full-window pane with a known outer
// terminal. A status line above the pane would offset absolute coordinates.
fn compatible_tmux(status: &str) -> bool {
    let parts: Vec<_> = status.trim().split('|').collect();
    matches!(
        parts.as_slice(),
        [
            "on" | "all",
            "1",
            "0",
            "0",
            "xterm-kitty" | "xterm-ghostty",
            "0",
            "1",
            "bottom",
            "1"
        ]
    )
}

fn tmux_graphics() -> bool {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let Ok(pane) = std::env::var("TMUX_PANE") else {
        return false;
    };
    if !pane.starts_with('%') || pane[1..].parse::<u32>().is_err() {
        return false;
    }
    let query = concat!(
        "#{allow-passthrough}|#{window_panes}|#{pane_left}|#{pane_top}|",
        "#{client_termname}|#{pane_in_mode}|#{window_active}|",
        "#{status-position}|#{session_attached}"
    );
    let Ok(mut child) = Command::new("tmux")
        .args(["display-message", "-p", "-t", &pane, query])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let end = Instant::now() + Duration::from_millis(100);
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    child.wait_with_output().is_ok_and(|out| {
        out.status.success() && compatible_tmux(&String::from_utf8_lossy(&out.stdout))
    })
}

fn kitty_packet(
    out: &mut dyn Write,
    p: Placement,
    command: &[u8],
    position: bool,
) -> io::Result<()> {
    if p.protocol == Protocol::KittyTmux {
        out.write_all(b"\x1bPtmux;")?;
        if position {
            write!(out, "\x1b\x1b7\x1b\x1b[{};{}H", p.y + 1, p.x + 1)?;
        }
        out.write_all(b"\x1b\x1b_G")?;
        out.write_all(command)?;
        out.write_all(b"\x1b\x1b\\")?;
        if position {
            out.write_all(b"\x1b\x1b8")?;
        }
    } else {
        out.write_all(b"\x1b_G")?;
        out.write_all(command)?;
    }
    out.write_all(b"\x1b\\")
}

#[derive(Default)]
pub(crate) struct Layer(Option<Placement>);
impl Layer {
    pub fn clear_before(&mut self, out: &mut dyn Write, next: Option<Placement>) -> io::Result<()> {
        if self.0 == next {
            return Ok(());
        }
        let Some(old) = self.0.take() else {
            return Ok(());
        };
        if matches!(old.protocol, Protocol::Kitty | Protocol::KittyTmux) {
            kitty_packet(
                out,
                old,
                format!("a=d,d=I,i={},q=2", kitty_id(old.id)).as_bytes(),
                false,
            )?;
        } else {
            write!(out, "\x1b7")?;
            for y in old.y..old.y.saturating_add(old.rows) {
                write!(out, "\x1b[{};{}H\x1b[{}X", y + 1, old.x + 1, old.cols)?;
            }
            write!(out, "\x1b8")?;
        }
        out.flush()
    }
    pub fn draw(&mut self, out: &mut dyn Write, paint: &Paint) -> io::Result<()> {
        let p = paint.placement;
        if self.0 == Some(p) {
            return Ok(());
        }
        if paint.data.bytes().any(|b| !(32..127).contains(&b)) {
            return Err(io::Error::other("invalid terminal image data"));
        }
        write!(out, "\x1b7\x1b[{};{}H", p.y + 1, p.x + 1)?;
        match p.protocol {
            Protocol::Kitty | Protocol::KittyTmux => {
                let mut chunks = paint.data.as_bytes().chunks(4096).peekable();
                let mut first = true;
                let mut command = Vec::with_capacity(4200);
                while let Some(chunk) = chunks.next() {
                    command.clear();
                    if first {
                        write!(command, "a=T,f=100,t=d,i={},C=1,q=2,", kitty_id(p.id))?;
                        first = false;
                    }
                    write!(command, "m={};", u8::from(chunks.peek().is_some()))?;
                    command.extend_from_slice(chunk);
                    kitty_packet(out, p, &command, true)?;
                }
            }
            Protocol::Iterm => write!(
                out,
                "\x1b]1337;File=inline=1;width={}px;height={}px;doNotMoveCursor=1:{}\x07",
                p.width, p.height, paint.data
            )?,
            Protocol::Sixel => write!(out, "\x1bP0;1;0q{}\x1b\\", paint.data)?,
            Protocol::Text => {}
        }
        write!(out, "\x1b8")?;
        self.0 = Some(p);
        out.flush()
    }
}
fn kitty_id(id: u64) -> u32 {
    0x52000000 | (id as u32 & 0x00ffffff)
}
impl Drop for Layer {
    fn drop(&mut self) {
        if self.0.is_some() {
            let _ = self.clear_before(&mut io::stdout(), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_image_tmux_requires_a_single_unobscured_supported_pane() {
        let ok = "on|1|0|0|xterm-kitty|0|1|bottom|1";
        assert!(compatible_tmux(ok));
        for line in [
            ok.replace("on|", "off|"),
            ok.replace("on|1", "on|2"),
            ok.replace("bottom", "top"),
            ok.replace("kitty", "256color"),
            ok.replace("bottom|1", "bottom|2"),
        ] {
            assert!(!compatible_tmux(&line));
        }
        let p = Placement {
            id: 10,
            protocol: Protocol::KittyTmux,
            x: 3,
            y: 4,
            cols: 2,
            rows: 1,
            width: 12,
            height: 10,
        };
        let mut buf = vec![];
        kitty_packet(&mut buf, p, b"m=0;AAAA", true).unwrap();
        assert_eq!(
            buf,
            b"\x1bPtmux;\x1b\x1b7\x1b\x1b[5;4H\x1b\x1b_Gm=0;AAAA\x1b\x1b\\\x1b\x1b8\x1b\\"
        );
    }
}

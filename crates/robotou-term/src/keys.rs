//! Turning key presses into the bytes a terminal program expects (xterm conventions), and
//! mapping vt100 colours onto ratatui colours.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::Color;

const ESC: u8 = 0x1b;

/// The bytes for a key press. `app_cursor` is the program's application cursor mode (DECCKM),
/// which changes the plain arrow and Home/End sequences. Returns `None` for keys with no
/// byte form.
pub fn encode_key(key: KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let mods = key.modifiers;
    let shift = mods.contains(KeyModifiers::SHIFT);
    let alt = mods.contains(KeyModifiers::ALT);
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    // xterm's modifier parameter: 1 + shift + 2*alt + 4*ctrl.
    let param = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);

    let mut out = Vec::new();
    match key.code {
        KeyCode::Char(c) if ctrl => {
            let byte = ctrl_byte(c)?;
            push_alt(&mut out, alt);
            out.push(byte);
        }
        KeyCode::Char(c) => {
            push_alt(&mut out, alt);
            let mut utf8 = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
        }
        KeyCode::Enter => {
            push_alt(&mut out, alt);
            out.push(b'\r');
        }
        KeyCode::Tab if shift => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Tab => {
            push_alt(&mut out, alt);
            out.push(b'\t');
        }
        KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Backspace => {
            push_alt(&mut out, alt);
            out.push(0x7f);
        }
        KeyCode::Esc => {
            push_alt(&mut out, alt);
            out.push(ESC);
        }
        KeyCode::Up => cursor_key(&mut out, b'A', app_cursor, param),
        KeyCode::Down => cursor_key(&mut out, b'B', app_cursor, param),
        KeyCode::Right => cursor_key(&mut out, b'C', app_cursor, param),
        KeyCode::Left => cursor_key(&mut out, b'D', app_cursor, param),
        KeyCode::Home => cursor_key(&mut out, b'H', app_cursor, param),
        KeyCode::End => cursor_key(&mut out, b'F', app_cursor, param),
        KeyCode::Insert => tilde_key(&mut out, 2, param),
        KeyCode::Delete => tilde_key(&mut out, 3, param),
        KeyCode::PageUp => tilde_key(&mut out, 5, param),
        KeyCode::PageDown => tilde_key(&mut out, 6, param),
        KeyCode::F(n) => function_key(&mut out, n, param)?,
        _ => return None,
    }
    Some(out)
}

/// Alt in front of a key is sent as an Escape byte.
fn push_alt(out: &mut Vec<u8>, alt: bool) {
    if alt {
        out.push(ESC);
    }
}

/// The control byte for Ctrl plus `c`, as xterm sends it.
fn ctrl_byte(c: char) -> Option<u8> {
    let lower = c.to_ascii_lowercase();
    Some(match lower {
        'a'..='z' => (lower as u8) - b'a' + 1,
        ' ' | '@' | '2' => 0,
        '[' | '3' => 27,
        '\\' | '4' => 28,
        ']' | '5' => 29,
        '^' | '6' => 30,
        '_' | '/' | '7' => 31,
        '?' | '8' => 127,
        _ => return None,
    })
}

/// Arrow and Home/End keys. With modifiers the xterm form `ESC [ 1 ; n X` is used; without
/// them the form depends on application cursor mode (`ESC O X` or `ESC [ X`).
fn cursor_key(out: &mut Vec<u8>, letter: u8, app_cursor: bool, param: u8) {
    if param > 1 {
        out.extend_from_slice(format!("\x1b[1;{param}{}", letter as char).as_bytes());
    } else if app_cursor {
        out.extend_from_slice(&[ESC, b'O', letter]);
    } else {
        out.extend_from_slice(&[ESC, b'[', letter]);
    }
}

/// Keys written as `ESC [ code ~`, with the modifier as `code ; n` when there is one.
fn tilde_key(out: &mut Vec<u8>, code: u8, param: u8) {
    if param > 1 {
        out.extend_from_slice(format!("\x1b[{code};{param}~").as_bytes());
    } else {
        out.extend_from_slice(format!("\x1b[{code}~").as_bytes());
    }
}

/// F1 to F12. F1 to F4 use SS3 letters; F5 and up use the tilde codes.
fn function_key(out: &mut Vec<u8>, n: u8, param: u8) -> Option<()> {
    match n {
        1..=4 => {
            let letter = b"PQRS"[usize::from(n - 1)] as char;
            if param > 1 {
                out.extend_from_slice(format!("\x1b[1;{param}{letter}").as_bytes());
            } else {
                out.extend_from_slice(format!("\x1bO{letter}").as_bytes());
            }
        }
        5..=12 => {
            const CODES: [u8; 8] = [15, 17, 18, 19, 20, 21, 23, 24];
            tilde_key(out, CODES[usize::from(n - 5)], param);
        }
        _ => return None,
    }
    Some(())
}

/// Bytes for pasted text. With bracketed paste on, the text is wrapped in the markers so that
/// the program can tell it was pasted. Any end marker inside the text is removed first.
pub fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        let clean: String = text
            .chars()
            .filter(|character| *character != '\x1b')
            .collect();
        format!("\x1b[200~{clean}\x1b[201~").into_bytes()
    } else {
        text.as_bytes().to_vec()
    }
}

/// Maps a vt100 colour onto ratatui. The first 16 palette entries use the named colours so
/// they follow the user's terminal theme. The default colour becomes `Reset`.
pub fn map_color(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => match i {
            0 => Color::Black,
            1 => Color::Red,
            2 => Color::Green,
            3 => Color::Yellow,
            4 => Color::Blue,
            5 => Color::Magenta,
            6 => Color::Cyan,
            7 => Color::Gray,
            8 => Color::DarkGray,
            9 => Color::LightRed,
            10 => Color::LightGreen,
            11 => Color::LightYellow,
            12 => Color::LightBlue,
            13 => Color::LightMagenta,
            14 => Color::LightCyan,
            15 => Color::White,
            n => Color::Indexed(n),
        },
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

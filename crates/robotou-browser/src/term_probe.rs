//! What the terminal can draw, asked of it once when robotou starts.
//!
//! The environment names the terminal only when robotou runs in it directly: over SSH, `TERM`
//! is all that arrives, and the pixel view would fall back to half blocks in a terminal that
//! can show real images. So robotou asks the terminal itself, before anything else reads
//! the keyboard: whether it takes Kitty graphics, whether it has sixel (in its device
//! attributes), and how many pixels a character cell is. Every terminal answers the device
//! attributes query, and it is sent last, so its answer ends the wait; the wait reads only
//! until then, on the calling thread, so no reader is left behind to take a key.

use std::sync::OnceLock;

/// What the terminal answered.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Probed {
    /// It answered the Kitty graphics query.
    pub kitty: bool,
    /// Its device attributes include sixel graphics (4).
    pub sixel: bool,
    /// A character cell in pixels, (width, height).
    pub cell: Option<(u16, u16)>,
}

static PROBED: OnceLock<Probed> = OnceLock::new();

/// What [`probe_terminal`] found; nothing when it did not run.
pub fn probed() -> Probed {
    PROBED.get().copied().unwrap_or_default()
}

/// A Kitty graphics query (a 1x1 image, `a=q`: answered, never shown), the cell size in
/// pixels (`CSI 16 t`), the window size in pixels and in cells (`CSI 14 t`, `CSI 18 t`: for
/// terminals such as VTE that do not answer the first), then the primary device attributes
/// (`CSI c`).
#[cfg_attr(not(unix), allow(dead_code))]
const QUERY: &[u8] = b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[16t\x1b[14t\x1b[18t\x1b[c";

/// How long to wait for the answers: long enough for a slow SSH link.
#[cfg_attr(not(unix), allow(dead_code))]
const WAIT_MS: u64 = 700;

/// Asks the terminal what it can draw. Call once, with the terminal in raw mode and before
/// anything reads the keyboard. Does nothing when stdin or stdout is not a terminal, and on
/// Windows, where the environment names the terminal.
pub fn probe_terminal() {
    #[cfg(unix)]
    if let Some(found) = unix::ask() {
        let _ = PROBED.set(found);
    }
}

#[cfg(unix)]
mod unix {
    use std::io::{IsTerminal, Write};
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    use super::{parse, Probed, QUERY, WAIT_MS};

    pub(super) fn ask() -> Option<Probed> {
        let stdin = std::io::stdin();
        let mut out = std::io::stdout();
        if !stdin.is_terminal() || !out.is_terminal() {
            return None;
        }
        out.write_all(QUERY).and_then(|()| out.flush()).ok()?;
        let fd = stdin.as_raw_fd();
        let deadline = Instant::now() + Duration::from_millis(WAIT_MS);
        let mut answer = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd, for the length given.
            let ready = unsafe { libc::poll(&mut poll, 1, left.as_millis() as libc::c_int) };
            if ready < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            if ready <= 0 {
                break;
            }
            let mut buf = [0u8; 256];
            // SAFETY: reads at most `buf.len()` bytes into `buf`.
            let read = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if read <= 0 {
                break;
            }
            answer.extend_from_slice(&buf[..read as usize]);
            let (found, done) = parse(&answer);
            if done {
                return Some(found);
            }
        }
        Some(parse(&answer).0)
    }
}

/// Reads the terminal's answers so far, and whether the last one (the device attributes) is in.
#[cfg_attr(not(unix), allow(dead_code))]
fn parse(answer: &[u8]) -> (Probed, bool) {
    let text = String::from_utf8_lossy(answer);
    let mut found = Probed {
        kitty: text.contains("\x1b_Gi=31;OK"),
        ..Probed::default()
    };
    // Cell size: CSI 6 ; height ; width t, else the window in pixels (CSI 4 ; height ; width t)
    // over the window in cells (CSI 8 ; rows ; columns t).
    let cell = window_report(&text, 6);
    let pixels = window_report(&text, 4);
    let cells = window_report(&text, 8);
    found.cell = cell.or(match (pixels, cells) {
        (Some((width, height)), Some((columns, rows))) => {
            Some((width / columns, height / rows)).filter(|&(w, h)| w > 0 && h > 0)
        }
        _ => None,
    });
    // Device attributes: CSI ? n ; n ; … c
    let mut done = false;
    for (start, _) in text.match_indices("\x1b[?") {
        let rest = &text[start + 3..];
        let Some(end) = rest.find(|c: char| !c.is_ascii_digit() && c != ';') else {
            continue;
        };
        if rest[end..].starts_with('c') {
            done = true;
            found.sixel = rest[..end].split(';').any(|n| n == "4");
        }
    }
    (found, done)
}

/// The (width, height) in a window report `CSI kind ; height ; width t`, when both are above 0.
#[cfg_attr(not(unix), allow(dead_code))]
fn window_report(text: &str, kind: u8) -> Option<(u16, u16)> {
    let prefix = format!("\x1b[{kind};");
    let start = text.find(&prefix)?;
    let rest = &text[start + prefix.len()..];
    let end = rest.find('t')?;
    let mut numbers = rest[..end].split(';').map(|n| n.parse::<u16>().ok());
    match (numbers.next(), numbers.next()) {
        (Some(Some(height)), Some(Some(width))) if height > 0 && width > 0 => Some((width, height)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_read() {
        // Kitty: graphics, cell size, attributes without sixel.
        let kitty = b"\x1b_Gi=31;OK\x1b\\\x1b[6;20;10t\x1b[?62;22c";
        assert_eq!(
            parse(kitty),
            (
                Probed {
                    kitty: true,
                    sixel: false,
                    cell: Some((10, 20))
                },
                true
            )
        );
        // A sixel terminal without Kitty graphics or a cell size.
        let sixel = b"\x1b[?62;4;6;22c";
        assert_eq!(
            parse(sixel),
            (
                Probed {
                    sixel: true,
                    ..Probed::default()
                },
                true
            )
        );
        // VTE: no cell size, but the window in pixels and in cells; no sixel in the attributes.
        let vte = b"\x1b[4;680;1210t\x1b[8;34;121t\x1b[?61;1;21;22;28c";
        assert_eq!(
            parse(vte),
            (
                Probed {
                    cell: Some((10, 20)),
                    ..Probed::default()
                },
                true
            )
        );
        // Not done until the attributes arrive; a 4 elsewhere is not sixel.
        assert!(!parse(b"\x1b[6;16;8t").1);
        assert!(!parse(b"\x1b[?64;14c").0.sixel);
    }
}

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
    /// Inside tmux: the version of the VTE terminal (GNOME Terminal and the like) around it,
    /// from its secondary device attributes asked through tmux (8000 is VTE 0.80).
    pub outer_vte: Option<u32>,
    /// Inside tmux: the terminal around it has sixel (its own primary device attributes, asked
    /// through tmux, include 4): images are sent to it through tmux.
    pub outer_sixel: bool,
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

/// Inside tmux: the cell and window sizes, the secondary device attributes (`CSI > c`) of the
/// terminal around tmux, sent through tmux (`allow-passthrough`), then tmux's own primary device
/// attributes. The outer terminal's answer tells a VTE apart, which draws block octants, though
/// inside tmux its `VTE_VERSION` never arrives. No Kitty graphics query: tmux does not pass
/// Kitty images, and takes the query for a window title.
#[cfg_attr(not(unix), allow(dead_code))]
const QUERY_TMUX: &[u8] = b"\x1b[16t\x1b[14t\x1b[18t\x1bPtmux;\x1b\x1b[>c\x1b\x1b[c\x1b\\\x1b[c";

/// How long to wait for the answers: long enough for a slow SSH link.
#[cfg_attr(not(unix), allow(dead_code))]
const WAIT_MS: u64 = 700;

/// Inside tmux, the outer terminal answers from across the SSH link, after tmux.
#[cfg_attr(not(unix), allow(dead_code))]
const WAIT_TMUX_MS: u64 = 1000;

/// Whether robotou runs inside tmux.
#[cfg_attr(not(unix), allow(dead_code))]
fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some_and(|v| !v.is_empty())
}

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

    use super::{in_tmux, parse, Probed, QUERY, QUERY_TMUX, WAIT_MS, WAIT_TMUX_MS};

    pub(super) fn ask() -> Option<Probed> {
        let stdin = std::io::stdin();
        let mut out = std::io::stdout();
        if !stdin.is_terminal() || !out.is_terminal() {
            return None;
        }
        let tmux = in_tmux();
        if tmux {
            // Lets the query reach the terminal around tmux (and its answer come back), in
            // robotou's own pane only.
            let _ = std::process::Command::new("tmux")
                .args(["set-option", "-p", "allow-passthrough", "on"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        let (query, wait) = if tmux {
            (QUERY_TMUX, WAIT_TMUX_MS)
        } else {
            (QUERY, WAIT_MS)
        };
        out.write_all(query).and_then(|()| out.flush()).ok()?;
        let fd = stdin.as_raw_fd();
        let deadline = Instant::now() + Duration::from_millis(wait);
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
            let (found, done) = parse(&answer, tmux);
            if done {
                return Some(trusted(found, tmux));
            }
        }
        Some(trusted(parse(&answer, tmux).0, tmux))
    }

    /// tmux says it has sixel whenever it was built with it, also for a terminal that cannot
    /// show sixel: believed only when tmux knows its terminal can (the `sixel` feature).
    fn trusted(mut found: Probed, tmux: bool) -> Probed {
        if tmux && found.sixel {
            let features = std::process::Command::new("tmux")
                .args(["display-message", "-p", "#{client_termfeatures}"])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
                .unwrap_or_default();
            found.sixel = features.split(',').any(|f| f.trim() == "sixel");
        }
        found
    }
}

/// Reads the terminal's answers so far, and whether the last one (the device attributes) is in;
/// inside `tmux`, also the outer terminal's secondary device attributes.
#[cfg_attr(not(unix), allow(dead_code))]
fn parse(answer: &[u8], tmux: bool) -> (Probed, bool) {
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
    // Device attributes: CSI ? n ; n ; … c. Inside tmux, tmux's own answer starts 1;2 and
    // another is the terminal around it.
    let mut done = false;
    let mut outer_da1 = false;
    for (start, _) in text.match_indices("\x1b[?") {
        let rest = &text[start + 3..];
        let Some(end) = rest.find(|c: char| !c.is_ascii_digit() && c != ';') else {
            continue;
        };
        if rest[end..].starts_with('c') {
            let params = &rest[..end];
            let sixel = params.split(';').any(|n| n == "4");
            if tmux && !params.starts_with("1;2") {
                outer_da1 = true;
                found.outer_sixel = sixel;
            } else {
                done = true;
                found.sixel = sixel;
            }
        }
    }
    // Secondary device attributes: CSI > kind ; version ; n c. VTE's kind is 65; tmux (84)
    // answers too, for itself.
    for (start, _) in text.match_indices("\x1b[>") {
        let rest = &text[start + 3..];
        let Some(end) = rest.find(|c: char| !c.is_ascii_digit() && c != ';') else {
            continue;
        };
        if rest[end..].starts_with('c') {
            let mut numbers = rest[..end].split(';');
            if numbers.next() == Some("65") {
                found.outer_vte = numbers.next().and_then(|v| v.parse().ok());
            }
        }
    }
    // The terminal around tmux answers in order: its primary attributes come last.
    (found, done && (!tmux || outer_da1))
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
            parse(kitty, false),
            (
                Probed {
                    kitty: true,
                    sixel: false,
                    cell: Some((10, 20)),
                    outer_vte: None,
                    outer_sixel: false
                },
                true
            )
        );
        // A sixel terminal without Kitty graphics or a cell size.
        let sixel = b"\x1b[?62;4;6;22c";
        assert_eq!(
            parse(sixel, false),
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
            parse(vte, false),
            (
                Probed {
                    cell: Some((10, 20)),
                    ..Probed::default()
                },
                true
            )
        );
        // Not done until the attributes arrive; a 4 elsewhere is not sixel.
        assert!(!parse(b"\x1b[6;16;8t", false).1);
        assert!(!parse(b"\x1b[?64;14c", false).0.sixel);
    }

    #[test]
    fn inside_tmux_the_terminal_around_it_is_heard() {
        // tmux answers at once; the VTE around it answers later, over the link.
        let tmux_only = b"\x1b[?1;2;4c\x1b[>84;0;0c";
        assert!(!parse(tmux_only, true).1, "waits for the outer terminal");
        let vte = b"\x1b[?1;2;4c\x1b[>84;0;0c\x1b[>65;8000;1c\x1b[?65;1;9c";
        assert_eq!(
            parse(vte, true),
            (
                Probed {
                    sixel: true,
                    outer_vte: Some(8000),
                    ..Probed::default()
                },
                true
            )
        );
        // The same VTE with sixel turned on in its profile.
        let vte_sixel = b"\x1b[?1;2;4c\x1b[>65;8000;1c\x1b[?65;1;4;9c";
        let found = parse(vte_sixel, true);
        assert!(found.1 && found.0.outer_sixel, "{found:?}");
        // Outside tmux, a terminal's attributes are its own.
        assert!(!parse(b"\x1b[?65;1;9c", false).0.outer_sixel);
    }
}

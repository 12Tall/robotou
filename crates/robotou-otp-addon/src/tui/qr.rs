//! Only accept an unambiguous, locally decoded OTP QR. Neither pixels nor QR
//! payloads belong in command history, the clipboard, messages or error text.
use super::*;
use robotou_capture::{Error, Image, Request};
use std::collections::VecDeque;

type Candidates = VecDeque<Entry>;

pub(super) enum Scan {
    Selecting(Request<Candidates>),
    Review(Candidates),
    // A different gesture between entries also works on terminals that send
    // a stream of Press events for a held key.
    Next(Candidates),
}

fn decode(image: Image) -> Candidates {
    decode_pixels(image.width, image.height, image.channels, image.pixels())
}

pub(super) fn decode_pixels(
    width: usize,
    height: usize,
    channels: usize,
    pixels: &[u8],
) -> Candidates {
    // Bound the detector's work even if the user selects a large monitor.
    let step = width.max(height).div_ceil(1600).max(1);
    if width / step < 21 || height / step < 21 {
        return Candidates::new();
    }
    let mut prepared =
        rqrr::PreparedImage::prepare_from_greyscale(width / step, height / step, |x, y| {
            let i = (y * width + x) * step * channels;
            let [r, g, b] = [pixels[i], pixels[i + 1], pixels[i + 2]].map(u32::from);
            ((299 * r + 587 * g + 114 * b) / 1000) as u8
        });
    let grids = prepared.detect_grids();
    let [grid] = grids.as_slice() else {
        return Candidates::new();
    };
    let mut payload = Zeroizing::new(Vec::new());
    if grid.decode_to(&mut *payload).is_err() {
        return Candidates::new();
    }
    let Ok(text) = std::str::from_utf8(&payload) else {
        return Candidates::new();
    };
    let Ok(entries) = robotou_otp::parse_any(text) else {
        return Candidates::new();
    };
    if entries.iter().any(|entry| {
        entry.label().chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    }) {
        return Candidates::new();
    }
    entries.into()
}

impl OtpPane {
    pub(super) fn start_scan(&mut self) {
        if self.follow_keyring() {
            return;
        }
        let Some(open) = self.open_mut() else { return };
        if open.importing.is_some() {
            self.say(t!("importing…"));
            return;
        }
        open.clear_revealed();
        open.prompt = Some(Prompt::Scan(Scan::Selecting(Request::select(decode))));
    }

    pub(super) fn poll_scan(&mut self) -> bool {
        let Some(open) = self.open_mut() else {
            return false;
        };
        let Some(Prompt::Scan(Scan::Selecting(request))) = &open.prompt else {
            return false;
        };
        let Some(result) = request.poll() else {
            return false;
        };
        open.prompt = None;
        match result {
            Ok(entries) if entries.is_empty() => self.warn(t!("Select one valid OTP QR code.")),
            Ok(entries) => open.prompt = Some(Prompt::Scan(Scan::Review(entries))),
            Err(Error::Cancelled) => self.say(t!("cancelled")),
            Err(Error::TimedOut) => self.warn(t!("Screen selection timed out.")),
            Err(Error::TooLarge) => self.warn(t!("Select a smaller screen area.")),
            Err(Error::Unavailable) => self.warn(t!(
                "Screen capture unavailable. Check local desktop tools or use a to add a URI."
            )),
            Err(Error::Failed) => self.warn(t!(
                "No screenshot received. If you didn't cancel, check desktop permissions."
            )),
        }
        true
    }

    pub(super) fn scan_key(&mut self, scan: Scan, key: &KeyEvent) {
        if key.code == KeyCode::Char('L') {
            self.lock_on_purpose();
            return;
        }
        let generation = self.seen;
        if key.code == KeyCode::Esc || self.follow_keyring() || self.seen != generation {
            return;
        }
        let fresh_press =
            key.kind == ratatui::crossterm::event::KeyEventKind::Press && key.modifiers.is_empty();
        let mut scan = scan;
        if let Scan::Next(entries) = scan {
            scan = if fresh_press && key.code == KeyCode::Enter {
                Scan::Review(entries)
            } else {
                Scan::Next(entries)
            };
        } else if let Scan::Review(entries) = &mut scan {
            // Holding the confirmation key must not accept later migration entries.
            if fresh_press && matches!(key.code, KeyCode::Char('y' | 'n')) {
                if let Some(entry) = entries.pop_front() {
                    if key.code == KeyCode::Char('y') && !self.add_scanned(entry) {
                        return;
                    }
                }
                if entries.is_empty() {
                    return;
                }
                scan = Scan::Next(std::mem::take(entries));
            }
        }
        if let Some(open) = self.open_mut() {
            open.prompt = Some(Prompt::Scan(scan));
        }
    }

    fn add_scanned(&mut self, entry: Entry) -> bool {
        // Like group edits, admit the mutation before I/O and roll back if the
        // encrypted vault changed while the user was choosing a code.
        let keyring = Arc::clone(&self.keyring);
        let Some(added) = keyring
            .with_generation(self.seen, true, || {
                self.open_mut().map(|open| open.vault.merge(vec![entry]))
            })
            .flatten()
        else {
            self.follow_keyring();
            return false;
        };
        if added == 0 {
            self.say(t!("Code already in vault."));
            return true;
        }
        if !self.save() {
            if let Some(open) = self.open_mut() {
                open.vault.entries.pop();
            }
            return false;
        }
        if let Some(open) = self.open_mut() {
            open.filter.clear();
            open.tag_filter = TagFilter::All;
            open.cursor.selected = open.vault.entries.len() - 1;
        }
        self.say(t!("Code added."));
        true
    }
}

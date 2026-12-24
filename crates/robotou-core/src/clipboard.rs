//! Copy and paste, shared by every pane: what the terminal copies, the editor pastes.
//!
//! The system clipboard is used through `arboard`, opened on first use. When it cannot be opened
//! (no display, over SSH, in CI), copies are kept in memory, so copy and paste still work inside
//! robotou, and are also sent to the outer terminal with OSC 52, which most terminals (Windows
//! Terminal, iTerm2, kitty, WezTerm, Alacritty, foot; tmux with `set-clipboard on`) put on the
//! clipboard of the machine you sit at.

use std::io::{IsTerminal, Write};
use std::sync::{Mutex, OnceLock};

/// A clipboard handle. [`Clipboard::new`] gives the process-wide one; [`Clipboard::internal_only`]
/// a private one that never touches the system, for tests.
pub struct Clipboard {
    handle: Handle,
}

/// Extra information kept with text copied by robotou's editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorCopy {
    /// The exact clipboard text.
    pub text: String,
    /// One piece per source cursor, in text order.
    pub parts: Vec<String>,
    /// Number of cursors that made the copy.
    pub cursor_count: usize,
    /// Whether the pieces are complete lines.
    pub whole_line: bool,
}

enum Handle {
    Shared,
    Own(Inner),
}

struct Inner {
    system: System,
    /// Copy kept in memory: the fallback, and what was copied last.
    internal: String,
    /// Whether to send copies to the outer terminal when the system clipboard is not available.
    osc52: bool,
    editor_copy: Option<EditorCopy>,
}

enum System {
    /// Not tried yet.
    Untried,
    /// Created and usable.
    Ready(arboard::Clipboard),
    /// Failed once or disabled; never tried again.
    Unavailable,
}

/// Where a copy went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copied {
    /// The system clipboard.
    System,
    /// The outer terminal, with OSC 52 (it may or may not support it), and robotou's own copy.
    Terminal,
    /// Only robotou's own copy.
    Internal,
}

fn shared() -> &'static Mutex<Inner> {
    static SHARED: OnceLock<Mutex<Inner>> = OnceLock::new();
    SHARED.get_or_init(|| {
        Mutex::new(Inner {
            system: System::Untried,
            internal: String::new(),
            osc52: true,
            editor_copy: None,
        })
    })
}

impl Default for Clipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Clipboard {
    /// The process-wide clipboard.
    pub fn new() -> Self {
        Clipboard {
            handle: Handle::Shared,
        }
    }

    /// A clipboard of its own that never touches the system clipboard or the terminal. Tests
    /// use it: they run in parallel and must not share state.
    pub fn internal_only() -> Self {
        Clipboard {
            handle: Handle::Own(Inner {
                system: System::Unavailable,
                internal: String::new(),
                osc52: false,
                editor_copy: None,
            }),
        }
    }

    fn with<R>(&mut self, f: impl FnOnce(&mut Inner) -> R) -> R {
        match &mut self.handle {
            Handle::Own(inner) => f(inner),
            Handle::Shared => {
                let mut inner = shared().lock().unwrap_or_else(|e| e.into_inner());
                f(&mut inner)
            }
        }
    }

    /// Puts `text` on the clipboard and says where it went. The in-memory copy is always updated;
    /// a failing system clipboard is dropped for good.
    pub fn set(&mut self, text: &str) -> Copied {
        self.with(|inner| {
            inner.editor_copy = None;
            inner.set(text)
        })
    }

    #[cfg(feature = "image-clipboard")]
    pub fn image_rgba(&mut self) -> Option<(usize, usize, Vec<u8>)> {
        self.with(|inner| {
            let image = inner.system()?.get_image().ok()?;
            Some((image.width, image.height, image.bytes.into_owned()))
        })
    }

    #[cfg(feature = "image-clipboard")]
    pub fn set_image(&mut self, width: usize, height: usize, rgba: &[u8]) -> bool {
        self.with(|inner| {
            let Some(system) = inner.system() else {
                return false;
            };
            if system
                .set_image(arboard::ImageData {
                    width,
                    height,
                    bytes: rgba.into(),
                })
                .is_err()
            {
                return false;
            }
            inner.internal.clear();
            inner.editor_copy = None;
            true
        })
    }

    /// Puts editor text and its pieces on the clipboard as one shared value.
    pub fn set_editor(&mut self, copy: EditorCopy) -> Copied {
        self.with(|inner| {
            let result = inner.set(&copy.text);
            inner.editor_copy = Some(copy);
            result
        })
    }

    /// The clipboard text and matching editor information, when robotou copied that exact text.
    pub fn get_editor(&mut self) -> Option<(String, Option<EditorCopy>)> {
        self.with(|inner| {
            let text = inner.get()?;
            let copy = inner
                .editor_copy
                .as_ref()
                .filter(|copy| copy.text == text)
                .cloned();
            Some((text, copy))
        })
    }

    /// Files copied in a desktop file manager. Never interpret arbitrary
    /// clipboard text as permission to read a local file.
    pub fn file_list(&mut self) -> Vec<std::path::PathBuf> {
        self.with(|inner| {
            inner
                .system()
                .and_then(|clipboard| clipboard.get().file_list().ok())
                .unwrap_or_default()
        })
    }

    /// The clipboard text: the system clipboard when it holds text, else the in-memory copy.
    /// `None` when nothing has been copied.
    pub fn get(&mut self) -> Option<String> {
        self.with(Inner::get)
    }
}

impl Inner {
    /// The system clipboard, opened on the first call. Failure is remembered.
    fn system(&mut self) -> Option<&mut arboard::Clipboard> {
        if matches!(self.system, System::Untried) {
            self.system = match arboard::Clipboard::new() {
                Ok(clipboard) => System::Ready(clipboard),
                Err(_) => System::Unavailable,
            };
        }
        match &mut self.system {
            System::Ready(clipboard) => Some(clipboard),
            _ => None,
        }
    }

    fn set(&mut self, text: &str) -> Copied {
        self.internal = text.to_string();
        if let Some(clipboard) = self.system() {
            if clipboard.set_text(text).is_ok() {
                return Copied::System;
            }
            self.system = System::Unavailable;
        }
        let mut out = std::io::stdout();
        if self.osc52 && out.is_terminal() {
            let sent = out
                .write_all(osc52(text).as_bytes())
                .and_then(|()| out.flush());
            if sent.is_ok() {
                return Copied::Terminal;
            }
        }
        Copied::Internal
    }

    fn get(&mut self) -> Option<String> {
        let system = self
            .system()
            .and_then(|clipboard| clipboard.get_text().ok());
        match system {
            Some(text) if !text.is_empty() => Some(text),
            _ if self.internal.is_empty() => None,
            _ => Some(self.internal.clone()),
        }
    }
}

/// What to add to a "copied" message when the copy did not reach the system clipboard.
pub fn copied_note(copied: Copied) -> String {
    let note = match copied {
        Copied::System => return String::new(),
        Copied::Terminal => {
            crate::i18n::tr("sent to your terminal's clipboard; robotou keeps a copy to paste")
        }
        Copied::Internal => crate::i18n::tr("no system clipboard: it pastes only inside robotou"),
    };
    format!(" ({note})")
}

/// The OSC 52 sequence that asks the terminal to put `text` on its clipboard.
pub fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes()))
}

/// Standard base64 with padding.
fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_clipboard_round_trips_and_starts_empty() {
        let mut clipboard = Clipboard::internal_only();
        assert_eq!(clipboard.get(), None);
        assert_eq!(clipboard.set("one\ntwo\n"), Copied::Internal);
        assert_eq!(clipboard.get().as_deref(), Some("one\ntwo\n"));
        clipboard.set("next");
        assert_eq!(clipboard.get().as_deref(), Some("next"));
    }

    #[test]
    fn editor_copy_pieces_follow_only_the_copy_that_created_them() {
        let mut clipboard = Clipboard::internal_only();
        let copy = EditorCopy {
            text: "aa\nbb".into(),
            parts: vec!["aa".into(), "bb".into()],
            cursor_count: 2,
            whole_line: false,
        };
        clipboard.set_editor(copy.clone());
        assert_eq!(
            clipboard.get_editor(),
            Some((copy.text.clone(), Some(copy)))
        );
        clipboard.set("aa\nbb");
        assert_eq!(clipboard.get_editor(), Some(("aa\nbb".into(), None)));
    }

    #[test]
    fn base64_matches_the_rfc_examples() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded, "{plain}");
        }
        assert_eq!(osc52("hi"), "\x1b]52;c;aGk=\x07");
    }
}

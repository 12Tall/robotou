//! Copy and paste. The system clipboard is used through `arboard`, created on first use. Any
//! failure (no display, SSH, CI, a non-text clipboard) falls back to a copy kept in memory, so
//! copy and paste always work inside the editor.

/// The clipboard the editor copies to and pastes from.
pub struct Clipboard {
    system: System,
    /// Copy kept in memory: the fallback, and what was copied last.
    internal: String,
}

enum System {
    /// Not tried yet.
    Untried,
    /// Created and usable.
    Ready(arboard::Clipboard),
    /// Failed once or disabled; never tried again.
    Unavailable,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl Clipboard {
    /// A clipboard that uses the system clipboard when it can be opened.
    pub fn new() -> Self {
        Clipboard {
            system: System::Untried,
            internal: String::new(),
        }
    }

    /// A clipboard that never touches the system clipboard. Used by tests, which run in
    /// parallel and must not share state.
    #[cfg(test)]
    pub fn internal_only() -> Self {
        Clipboard {
            system: System::Unavailable,
            internal: String::new(),
        }
    }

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

    /// Puts `text` on the clipboard and says whether the system clipboard took it. A failing
    /// system clipboard is dropped; the in-memory copy is always updated.
    pub fn set(&mut self, text: &str) -> bool {
        self.internal = text.to_string();
        let ok = match self.system() {
            Some(clipboard) => clipboard.set_text(text).is_ok(),
            None => return false,
        };
        if !ok {
            self.system = System::Unavailable;
        }
        ok
    }

    /// The clipboard text: the system clipboard when it holds text, else the in-memory copy.
    /// `None` when nothing has been copied.
    pub fn get(&mut self) -> Option<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_clipboard_round_trips_and_starts_empty() {
        let mut clipboard = Clipboard::internal_only();
        assert_eq!(clipboard.get(), None);
        clipboard.set("one\ntwo\n");
        assert_eq!(clipboard.get().as_deref(), Some("one\ntwo\n"));
        clipboard.set("next");
        assert_eq!(clipboard.get().as_deref(), Some("next"));
    }

    #[test]
    fn unavailable_system_falls_back_without_error() {
        let mut clipboard = Clipboard::internal_only();
        clipboard.set("kept");
        assert!(matches!(clipboard.system, System::Unavailable));
        assert_eq!(clipboard.get().as_deref(), Some("kept"));
    }
}

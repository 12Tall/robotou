//! A one-key alternative to holding Alt. Translate before normal dispatch so
//! remaps, unbindings, popup ownership and confirmation checks still apply.
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use robotou_core::keymap::{Chord, Keymap};

pub(crate) fn binding(map: &Keymap, context: &str) -> Option<Chord> {
    map.preferred_binding(Some(context), |b| b.command.as_str() == "keys.prefix")
        .map(|b| b.chord)
}

pub(crate) fn label(chord: Chord, prefix: Option<Chord>) -> String {
    let label = prefix_label(chord, prefix);
    if cfg!(target_os = "macos") && robotou_core::graphics::cell_size().is_some() {
        mac_label(&label)
    } else {
        label
    }
}

fn mac_label(label: &str) -> String {
    label
        .replace("Alt+", "⌥+")
        .replace("PgUp", "Fn+↑")
        .replace("PgDn", "Fn+↓")
}

fn prefix_label(chord: Chord, prefix: Option<Chord>) -> String {
    let Some(prefix) = prefix else {
        return chord.to_string();
    };
    let mut next = chord;
    if chord.mods.contains(KeyModifiers::ALT) {
        next.mods.remove(KeyModifiers::ALT);
        next.code = match chord.code {
            KeyCode::PageUp => KeyCode::Char('['),
            KeyCode::PageDown => KeyCode::Char(']'),
            // These have a dedicated meaning after the prefix.
            KeyCode::Up | KeyCode::Down if next.mods.is_empty() => return chord.to_string(),
            KeyCode::Char('[' | ']' | '{' | '}') | KeyCode::Esc => return chord.to_string(),
            code => code,
        };
    } else if chord.mods.is_empty() {
        next.code = match chord.code {
            KeyCode::PageUp => KeyCode::Up,
            KeyCode::PageDown => KeyCode::Down,
            _ => return chord.to_string(),
        };
    } else {
        return chord.to_string();
    }
    format!("{prefix} {next}")
}

#[derive(Default)]
pub(crate) struct Prefix {
    pub pending: bool,
}

impl Prefix {
    pub fn translate(
        &mut self,
        mut key: KeyEvent,
        map: &Keymap,
        context: &str,
    ) -> Option<KeyEvent> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if !self.pending {
            if map
                .lookup(&key, Some(context))
                .is_some_and(|b| b.command.as_str() == "keys.prefix")
            {
                self.pending = key.kind == KeyEventKind::Press;
                return None;
            }
            return Some(key);
        }
        if key.kind == KeyEventKind::Repeat || matches!(key.code, KeyCode::Modifier(_)) {
            return None;
        }
        self.pending = false;
        match key.code {
            KeyCode::Esc => return None,
            KeyCode::Up if key.modifiers.is_empty() => key.code = KeyCode::PageUp,
            KeyCode::Down if key.modifiers.is_empty() => key.code = KeyCode::PageDown,
            code => {
                key.modifiers.insert(KeyModifiers::ALT);
                // Legacy terminals send the shifted punctuation itself.
                if matches!(code, KeyCode::Char('{' | '}')) {
                    key.modifiers.insert(KeyModifiers::SHIFT);
                }
                key.code = match code {
                    KeyCode::Char('[' | '{') => KeyCode::PageUp,
                    KeyCode::Char(']' | '}') => KeyCode::PageDown,
                    other => other,
                };
            }
        }
        Some(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_mac_labels_follow_the_actual_binding() {
        assert_eq!(mac_label("Alt+N"), "⌥+N");
        assert_eq!(mac_label("Alt+Shift+PgDn"), "⌥+Shift+Fn+↓");
        assert_eq!(mac_label("Ctrl+PgUp"), "Ctrl+Fn+↑");
        assert_eq!(mac_label("F7 N"), "F7 N");
    }

    #[test]
    fn mac_prefix_pages_and_does_not_steal_shell_bindings() {
        let map = Keymap::preset("mac").unwrap();
        let mut prefix = Prefix::default();
        for (from, to) in [
            (KeyCode::Up, KeyCode::PageUp),
            (KeyCode::Down, KeyCode::PageDown),
        ] {
            assert!(prefix
                .translate(KeyCode::F(12).into(), &map, "editor")
                .is_none());
            assert_eq!(
                prefix.translate(from.into(), &map, "editor"),
                Some(to.into())
            );
        }
        prefix.translate(KeyCode::F(12).into(), &map, "terminal");
        let f = prefix
            .translate(KeyCode::Char('f').into(), &map, "terminal")
            .unwrap();
        assert_eq!(
            map.lookup(&f, Some("terminal")).unwrap().command.as_str(),
            "pane.key"
        );
        assert_eq!(binding(&Keymap::defaults(), "editor"), None);
        assert_eq!(binding(&Keymap::vscode(), "editor"), None);
    }
}

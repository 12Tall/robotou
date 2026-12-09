//! Key chords, `when` contexts, the default key table and user overrides from TOML.

use std::fmt;
use std::path::PathBuf;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;
use thiserror::Error;

use crate::command::CommandId;

/// Errors from parsing chords or keymap files.
#[derive(Debug, Error)]
pub enum KeymapError {
    /// A chord string could not be parsed.
    #[error("invalid key `{0}`")]
    BadChord(String),
    /// The keymap file is not valid TOML or has the wrong shape.
    #[error("invalid keymap: {0}")]
    Toml(#[from] toml::de::Error),
}

/// A key press: a key code plus modifiers, normalised so that equal presses compare equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Chord {
    /// The key.
    pub code: KeyCode,
    /// Held modifiers.
    pub mods: KeyModifiers,
}

impl Chord {
    /// Parses a chord such as `ctrl+shift+a`, `alt+pagedown`, `f12` or `ctrl+alt+\`.
    /// Modifiers are `ctrl`, `alt` and `shift`; the last part is the key.
    pub fn parse(text: &str) -> Result<Chord, KeymapError> {
        let bad = || KeymapError::BadChord(text.to_string());
        let parts: Vec<&str> = text.split('+').collect();
        let (key, mods) = parts.split_last().ok_or_else(bad)?;
        let mut mods_flags = KeyModifiers::NONE;
        for m in mods {
            mods_flags |= match m.trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" => KeyModifiers::CONTROL,
                "alt" => KeyModifiers::ALT,
                "shift" => KeyModifiers::SHIFT,
                _ => return Err(bad()),
            };
        }
        let code = parse_key(key.trim()).ok_or_else(bad)?;
        Ok(Chord::normalized(code, mods_flags))
    }

    /// Normalises a press so letters are lowercase and Shift is carried in the modifiers.
    fn normalized(code: KeyCode, mut mods: KeyModifiers) -> Chord {
        let code = match code {
            KeyCode::Char(c) if c.is_uppercase() => {
                mods |= KeyModifiers::SHIFT;
                KeyCode::Char(c.to_lowercase().next().unwrap_or(c))
            }
            KeyCode::BackTab => {
                mods |= KeyModifiers::SHIFT;
                KeyCode::Tab
            }
            other => other,
        };
        Chord { code, mods }
    }

    /// The chord of a key event received from the terminal.
    pub fn from_event(key: &KeyEvent) -> Chord {
        Chord::normalized(key.code, key.modifiers)
    }
}

fn parse_key(name: &str) -> Option<KeyCode> {
    let lower = name.to_ascii_lowercase();
    let code = match lower.as_str() {
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" | "pgdown" => KeyCode::PageDown,
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        "backspace" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "insert" | "ins" => KeyCode::Insert,
        "space" => KeyCode::Char(' '),
        "plus" => KeyCode::Char('+'),
        "minus" => KeyCode::Char('-'),
        "backslash" => KeyCode::Char('\\'),
        _ => {
            if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
                return (1..=24).contains(&n).then_some(KeyCode::F(n));
            }
            let mut chars = name.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            KeyCode::Char(c)
        }
    };
    Some(code)
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.mods.contains(KeyModifiers::CONTROL) {
            f.write_str("Ctrl+")?;
        }
        if self.mods.contains(KeyModifiers::ALT) {
            f.write_str("Alt+")?;
        }
        if self.mods.contains(KeyModifiers::SHIFT) {
            f.write_str("Shift+")?;
        }
        match self.code {
            KeyCode::Char(c) => write!(f, "{}", c.to_uppercase()),
            KeyCode::F(n) => write!(f, "F{n}"),
            KeyCode::PageUp => f.write_str("PgUp"),
            KeyCode::PageDown => f.write_str("PgDn"),
            other => write!(f, "{other:?}"),
        }
    }
}

/// A pane-kind condition for a binding, such as `editor` or `terminal`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct When(pub String);

/// One key binding. `args` come from the command text (`"pane.focus 1"` gives `pane.focus`
/// with `["1"]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    /// The key press.
    pub chord: Chord,
    /// Command to run.
    pub command: CommandId,
    /// Arguments passed to the command.
    pub args: Vec<String>,
    /// Pane-kind condition; `None` applies everywhere.
    pub when: Option<When>,
}

/// The full set of bindings. Later bindings override earlier ones for the same chord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    /// All bindings in definition order.
    pub bindings: Vec<Binding>,
}

#[derive(Debug, Deserialize)]
struct KeymapFile {
    #[serde(default)]
    bind: Vec<BindEntry>,
}

#[derive(Debug, Deserialize)]
struct BindEntry {
    key: String,
    command: String,
    #[serde(default)]
    when: Option<String>,
}

impl Default for Keymap {
    fn default() -> Self {
        Keymap::defaults()
    }
}

impl Keymap {
    /// An empty keymap.
    pub fn empty() -> Self {
        Keymap {
            bindings: Vec::new(),
        }
    }

    /// The built-in key table (JetBrains-style, see the milestone spec).
    pub fn defaults() -> Self {
        let mut km = Keymap::empty();
        let add = |km: &mut Keymap, key: &str, cmd: &str| {
            km.push_parsed(key, cmd, None)
                .expect("built-in key table must parse");
        };
        for key in ["alt+pageup", "ctrl+pageup"] {
            add(&mut km, key, "tab.prev");
        }
        for key in ["alt+pagedown", "ctrl+pagedown"] {
            add(&mut km, key, "tab.next");
        }
        // JetBrains' tool windows: again hides the one that is focused.
        add(&mut km, "alt+1", "panel.toggle_files");
        add(&mut km, "alt+9", "panel.toggle_git");
        add(&mut km, "alt+8", "panel.toggle_db");
        add(&mut km, "alt+7", "panel.toggle_mail");
        add(&mut km, "alt+6", "problems.open");
        add(&mut km, "alt+5", "debug.open");
        add(&mut km, "alt+0", "panel.toggle_agent");
        add(&mut km, "ctrl+shift+f12", "panel.hide_all");
        // The menus of the top row: File, Edit, View, Go, Run (Alt+R is the find bar's), Help.
        for (n, letter) in ['f', 'e', 'v', 'g', 'u', 'h'].into_iter().enumerate() {
            add(&mut km, &format!("alt+{letter}"), &format!("menu.bar {n}"));
        }
        // The shell's forward-word.
        km.push_parsed("alt+f", "pane.key", Some("terminal"))
            .expect("built-in key table must parse");
        add(&mut km, "alt+left", "subtab.prev");
        add(&mut km, "alt+right", "subtab.next");
        add(&mut km, "alt+t", "subtab.new");
        add(&mut km, "alt+w", "subtab.close");
        for (dir, key) in [
            ("left", "left"),
            ("right", "right"),
            ("up", "up"),
            ("down", "down"),
        ] {
            add(
                &mut km,
                &format!("alt+shift+{key}"),
                &format!("focus.{dir}"),
            );
            // Ctrl+Alt+Left and Right are the jump list; focus moves with Alt+Shift only.
            if dir == "up" || dir == "down" {
                add(&mut km, &format!("ctrl+alt+{key}"), &format!("focus.{dir}"));
            }
            add(
                &mut km,
                &format!("ctrl+alt+shift+{key}"),
                &format!("pane.resize {dir}"),
            );
        }
        add(&mut km, "ctrl+alt+\\", "pane.split_right");
        add(&mut km, "ctrl+alt+-", "pane.split_down");
        add(&mut km, "ctrl+f4", "pane.close");
        add(&mut km, "alt+f12", "panel.toggle_terminal");
        add(&mut km, "shift+f10", "context.open");
        add(&mut km, "ctrl+shift+a", "palette.open");
        add(&mut km, "alt+a", "palette.open");
        add(&mut km, "ctrl+shift+n", "goto.file");
        add(&mut km, "alt+n", "goto.file");
        add(&mut km, "ctrl+shift+f", "project.find");
        add(&mut km, "ctrl+alt+shift+n", "palette.open @");
        add(&mut km, "alt+shift+n", "palette.open @");
        add(&mut km, "alt+o", "workspace.pick");
        add(&mut km, "alt+d", "changes.show");
        add(&mut km, "ctrl+alt+s", "session.save");
        add(&mut km, "ctrl+q", "app.quit");
        add(&mut km, "ctrl+shift+q", "app.quit");
        add(&mut km, "alt+q", "app.quit");
        add(&mut km, "ctrl+alt+d", "app.detach");
        add(&mut km, "ctrl+alt+p", "remote.ports");
        add(&mut km, "ctrl+alt+left", "nav.back");
        add(&mut km, "ctrl+alt+right", "nav.forward");
        add(&mut km, "f5", "debug.continue");
        add(&mut km, "shift+f5", "debug.stop");
        add(&mut km, "f9", "debug.toggle_breakpoint");
        add(&mut km, "f10", "debug.step_over");
        add(&mut km, "f11", "debug.step_in");
        add(&mut km, "shift+f11", "debug.step_out");
        add(&mut km, "f2", "problems.next");
        add(&mut km, "shift+f2", "problems.prev");
        for (key, cmd) in [
            ("alt+j", "editor.cursor_next_match"),
            ("alt+shift+j", "editor.cursor_remove_last"),
            ("ctrl+alt+shift+j", "editor.cursor_all_matches"),
            ("ctrl+shift+up", "editor.cursor_above"),
            ("ctrl+shift+down", "editor.cursor_below"),
            ("ctrl+f", "editor.find"),
            ("ctrl+r", "editor.replace"),
            ("ctrl+g", "editor.goto_line"),
            ("f3", "editor.find_next"),
            ("shift+f3", "editor.find_prev"),
            ("ctrl+q", "editor.hover"),
            ("ctrl+b", "lsp.goto_definition"),
            ("alt+f7", "lsp.references"),
            ("ctrl+space", "editor.complete"),
            ("ctrl+@", "editor.complete"),
            ("shift+f6", "lsp.rename"),
            ("ctrl+alt+l", "lsp.format"),
            ("alt+enter", "lsp.code_action"),
            ("ctrl+f4", "editor.close_tab"),
            ("ctrl+tab", "editor.next_tab"),
            ("ctrl+enter", "editor.open_url"),
            ("ctrl+shift+tab", "editor.prev_tab"),
            // Recent files; only in the editor, as the shell uses Ctrl+E.
            ("ctrl+e", "goto.file"),
        ] {
            km.push_parsed(key, cmd, Some("editor"))
                .expect("built-in key table must parse");
        }
        for (key, command) in [
            ("alt+j", "editor.cursor_next_match"),
            ("alt+shift+j", "editor.cursor_remove_last"),
            ("ctrl+alt+shift+j", "editor.cursor_all_matches"),
            ("ctrl+shift+up", "editor.cursor_above"),
            ("ctrl+shift+down", "editor.cursor_below"),
            ("ctrl+enter", "sql.execute"),
            ("f6", "sql.focus"),
            ("ctrl+f", "editor.find"),
            ("ctrl+r", "editor.replace"),
            ("ctrl+g", "editor.goto_line"),
            ("f3", "editor.find_next"),
            ("shift+f3", "editor.find_prev"),
        ] {
            km.push_parsed(key, command, Some("sql"))
                .expect("SQL key table must parse");
        }
        for (key, command) in [
            ("alt+j", "editor.cursor_next_match"),
            ("alt+shift+j", "editor.cursor_remove_last"),
            ("ctrl+alt+shift+j", "editor.cursor_all_matches"),
            ("ctrl+shift+up", "editor.cursor_above"),
            ("ctrl+shift+down", "editor.cursor_below"),
            ("ctrl+f", "editor.find"),
            ("ctrl+r", "editor.replace"),
            ("ctrl+g", "editor.goto_line"),
            ("f3", "editor.find_next"),
            ("shift+f3", "editor.find_prev"),
        ] {
            km.push_parsed(key, command, Some("settings"))
                .expect("settings key table must parse");
        }
        km
    }

    /// The key table of a preset by its name in `[keys] preset`: `jetbrains` (the default) or
    /// `vscode`. `None` for another name.
    pub fn preset(name: &str) -> Option<Keymap> {
        match name.trim().to_ascii_lowercase().as_str() {
            "" | "jetbrains" | "intellij" => Some(Keymap::defaults()),
            "vscode" | "vs code" | "code" => Some(Keymap::vscode()),
            _ => None,
        }
    }

    /// VS Code's keys over the built-in table: the JetBrains keys that mean something else
    /// there are removed. The terminal keeps the shell's Ctrl+B, Ctrl+P and Ctrl+W.
    pub fn vscode() -> Self {
        let mut km = Keymap::defaults();
        let global: &[&str] = &[
            "ctrl+shift+a",
            "alt+a",
            "ctrl+shift+n",
            "alt+n",
            "ctrl+alt+shift+n",
            "alt+shift+n",
            "alt+1",
            "alt+9",
            "alt+8",
            "alt+7",
            "alt+6",
            "alt+5",
            "alt+0",
            "ctrl+shift+f12",
            "f2",
            "shift+f2",
            "alt+f12",
        ];
        for key in global {
            km.unbind(key, None);
        }
        for key in [
            "ctrl+e",
            "ctrl+b",
            "alt+f7",
            "shift+f6",
            "ctrl+alt+l",
            "ctrl+r",
            "ctrl+q",
        ] {
            km.unbind(key, Some("editor"));
        }
        for scope in ["sql", "settings"] {
            km.unbind("ctrl+r", Some(scope));
        }
        let mut add = |key: &str, cmd: &str, when: Option<&str>| {
            km.unbind(key, when);
            km.push_parsed(key, cmd, when)
                .expect("VS Code key table must parse");
        };
        for (key, cmd) in [
            ("ctrl+p", "goto.file"),
            ("alt+p", "goto.file"),
            ("ctrl+shift+p", "palette.open"),
            ("alt+shift+p", "palette.open"),
            ("f1", "palette.open"),
            ("ctrl+shift+o", "palette.open @"),
            ("ctrl+`", "panel.toggle_terminal"),
            // Alt+F12 stays the terminal's where Ctrl+` is not reported.
            ("alt+f12", "panel.toggle_terminal"),
            ("ctrl+b", "panel.toggle_files"),
            ("ctrl+shift+e", "panel.toggle_files"),
            ("ctrl+shift+g", "panel.toggle_git"),
            ("ctrl+shift+m", "problems.open"),
            ("f8", "problems.next"),
            ("shift+f8", "problems.prev"),
        ] {
            add(key, cmd, None);
        }
        for (key, cmd) in [
            ("ctrl+shift+l", "editor.cursor_all_matches"),
            ("f12", "lsp.goto_definition"),
            ("shift+f12", "lsp.references"),
            ("f2", "lsp.rename"),
            ("ctrl+.", "lsp.code_action"),
            ("shift+alt+f", "lsp.format"),
            ("ctrl+k", "editor.hover"),
            ("ctrl+h", "editor.replace"),
            ("ctrl+w", "editor.close_tab"),
            ("alt+left", "nav.back"),
            ("alt+right", "nav.forward"),
        ] {
            add(key, cmd, Some("editor"));
        }
        for scope in ["sql", "settings"] {
            add("ctrl+h", "editor.replace", Some(scope));
            add("ctrl+shift+l", "editor.cursor_all_matches", Some(scope));
        }
        for scope in ["sql", "mail", "problems", "usages", "sessions", "debug"] {
            add("ctrl+w", "pane.close", Some(scope));
        }
        for key in ["ctrl+b", "ctrl+p", "ctrl+w"] {
            add(key, "pane.key", Some("terminal"));
        }
        km
    }

    /// Removes the bindings of `key` with exactly the condition `when`.
    pub fn unbind(&mut self, key: &str, when: Option<&str>) {
        let chord = Chord::parse(key).expect("built-in key must parse");
        let when = when.map(|w| When(w.to_string()));
        self.bindings
            .retain(|b| !(b.chord == chord && b.when == when));
    }

    /// Adds a binding from its textual parts. `command` may carry arguments after a space.
    pub fn push_parsed(
        &mut self,
        key: &str,
        command: &str,
        when: Option<&str>,
    ) -> Result<(), KeymapError> {
        let chord = Chord::parse(key)?;
        let mut words = command.split_whitespace();
        let id = words
            .next()
            .ok_or_else(|| KeymapError::BadChord(key.to_string()))?;
        self.bindings.push(Binding {
            chord,
            command: CommandId::from(id),
            args: words.map(str::to_string).collect(),
            when: when.map(|w| When(w.to_string())),
        });
        Ok(())
    }

    /// Applies user overrides from a TOML document with `[[bind]]` entries:
    ///
    /// ```toml
    /// [[bind]]
    /// key = "ctrl+shift+a"
    /// command = "palette.open"
    /// when = "editor"   # optional
    /// ```
    ///
    /// An entry with an empty `command` removes the existing binding for that key and
    /// condition. Other entries are appended, so they win over the defaults.
    pub fn merge_toml(&mut self, src: &str) -> Result<(), KeymapError> {
        let file: KeymapFile = toml::from_str(src)?;
        let mut next = self.clone();
        for entry in file.bind {
            let chord = Chord::parse(&entry.key)?;
            let when = entry.when.as_deref().map(|w| When(w.to_string()));
            if entry.command.trim().is_empty() {
                next.bindings
                    .retain(|b| !(b.chord == chord && b.when == when));
            } else {
                next.push_parsed(&entry.key, &entry.command, entry.when.as_deref())?;
            }
        }
        *self = next;
        Ok(())
    }

    /// Finds the binding for a key press in the pane context `context` (the focused pane's
    /// `PaneKind::context`, or `None`). A binding whose `when` matches the context beats a
    /// global one; among equal candidates the last defined wins.
    pub fn lookup(&self, key: &KeyEvent, context: Option<&str>) -> Option<&Binding> {
        let chord = Chord::from_event(key);
        let scoped = context.and_then(|ctx| {
            self.bindings
                .iter()
                .rfind(|b| b.chord == chord && b.when.as_ref().is_some_and(|w| w.0 == ctx))
        });
        scoped.or_else(|| {
            self.bindings
                .iter()
                .rfind(|b| b.chord == chord && b.when.is_none())
        })
    }

    /// The chord shown for a command in hints and menus (first binding that has no `when`,
    /// else the first binding at all).
    pub fn chord_for(&self, command: &str) -> Option<String> {
        let mine = self
            .bindings
            .iter()
            .filter(|b| b.command.as_str() == command);
        mine.clone()
            .find(|b| b.when.is_none())
            .or_else(|| mine.clone().next())
            .map(|b| b.chord.to_string())
    }
}

/// Path of the user keymap: `<config dir>/robotou/keymap.toml`.
pub fn user_keymap_path() -> Option<PathBuf> {
    crate::config::keymap_path()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEventKind;

    fn ev(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn invalid_override_is_atomic_even_after_a_valid_entry() {
        let mut keymap = Keymap::defaults();
        let before = keymap.clone();
        let text =
            "[[bind]]\nkey='ctrl+q'\ncommand=''\n[[bind]]\nkey='invalid-key'\ncommand='app.quit'";
        assert!(keymap.merge_toml(text).is_err());
        assert_eq!(keymap, before);
    }

    #[test]
    fn parses_spec_chords() {
        assert_eq!(
            Chord::parse("ctrl+alt+\\").unwrap(),
            Chord {
                code: KeyCode::Char('\\'),
                mods: KeyModifiers::CONTROL | KeyModifiers::ALT
            }
        );
        assert_eq!(
            Chord::parse("alt+pagedown").unwrap(),
            Chord {
                code: KeyCode::PageDown,
                mods: KeyModifiers::ALT
            }
        );
        assert_eq!(
            Chord::parse("f12").unwrap(),
            Chord {
                code: KeyCode::F(12),
                mods: KeyModifiers::NONE
            }
        );
        assert_eq!(
            Chord::parse("ctrl+/").unwrap(),
            Chord {
                code: KeyCode::Char('/'),
                mods: KeyModifiers::CONTROL
            }
        );
    }

    #[test]
    fn uppercase_letters_normalise_to_shift() {
        let a = Chord::parse("ctrl+shift+a").unwrap();
        let b = Chord::from_event(&ev(
            KeyCode::Char('A'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        assert_eq!(a, b);
        let back_tab = Chord::from_event(&ev(KeyCode::BackTab, KeyModifiers::NONE));
        assert_eq!(back_tab, Chord::parse("shift+tab").unwrap());
    }

    #[test]
    fn rejects_bad_chords() {
        assert!(Chord::parse("hyper+a").is_err());
        assert!(Chord::parse("ctrl+nosuchkey").is_err());
        assert!(Chord::parse("f99").is_err());
        assert!(Chord::parse("").is_err());
    }

    #[test]
    fn chord_display_is_readable() {
        assert_eq!(
            Chord::parse("ctrl+shift+a").unwrap().to_string(),
            "Ctrl+Shift+A"
        );
        assert_eq!(
            Chord::parse("alt+pagedown").unwrap().to_string(),
            "Alt+PgDn"
        );
    }

    #[test]
    fn lookup_prefers_when_over_global() {
        let mut km = Keymap::empty();
        km.push_parsed("ctrl+s", "session.save", None).unwrap();
        km.push_parsed("ctrl+s", "editor.save", Some("editor"))
            .unwrap();
        let key = ev(KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(
            km.lookup(&key, Some("editor")).unwrap().command.as_str(),
            "editor.save"
        );
        assert_eq!(
            km.lookup(&key, Some("terminal")).unwrap().command.as_str(),
            "session.save"
        );
        assert_eq!(
            km.lookup(&key, None).unwrap().command.as_str(),
            "session.save"
        );
    }

    #[test]
    fn the_vscode_preset_replaces_the_jetbrains_keys() {
        assert!(Keymap::preset("emacs").is_none());
        assert_eq!(Keymap::preset(""), Some(Keymap::defaults()));
        let km = Keymap::preset("vscode").unwrap();
        let command = |key: &str, ctx: Option<&str>| {
            let chord = Chord::parse(key).unwrap();
            let event = KeyEvent::new(chord.code, chord.mods);
            km.lookup(&event, ctx).map(|b| {
                let mut text = b.command.as_str().to_string();
                for arg in &b.args {
                    text.push(' ');
                    text.push_str(arg);
                }
                text
            })
        };
        let e = Some("editor");
        let t = Some("terminal");
        assert_eq!(command("ctrl+p", e).as_deref(), Some("goto.file"));
        assert_eq!(
            command("ctrl+shift+p", None).as_deref(),
            Some("palette.open")
        );
        assert_eq!(command("f1", None).as_deref(), Some("palette.open"));
        assert_eq!(
            command("ctrl+shift+o", e).as_deref(),
            Some("palette.open @")
        );
        assert_eq!(command("f12", e).as_deref(), Some("lsp.goto_definition"));
        assert_eq!(command("shift+f12", e).as_deref(), Some("lsp.references"));
        assert_eq!(command("f2", e).as_deref(), Some("lsp.rename"));
        assert_eq!(command("f2", None), None);
        assert_eq!(command("f8", None).as_deref(), Some("problems.next"));
        assert_eq!(command("ctrl+.", e).as_deref(), Some("lsp.code_action"));
        assert_eq!(command("ctrl+b", e).as_deref(), Some("panel.toggle_files"));
        assert_eq!(
            command("ctrl+`", t).as_deref(),
            Some("panel.toggle_terminal")
        );
        assert_eq!(command("ctrl+w", e).as_deref(), Some("editor.close_tab"));
        assert_eq!(command("ctrl+h", e).as_deref(), Some("editor.replace"));
        assert_eq!(command("alt+left", e).as_deref(), Some("nav.back"));
        // JetBrains' meanings are gone.
        assert_eq!(command("alt+f7", e), None);
        assert_eq!(command("ctrl+shift+a", None), None);
        assert_eq!(command("alt+1", None), None);
        assert_eq!(command("ctrl+r", e), None);
        // The shell keeps its keys.
        for key in ["ctrl+b", "ctrl+p", "ctrl+w"] {
            assert_eq!(command(key, t).as_deref(), Some("pane.key"), "{key}");
        }
        // Kept by both: find, line, save session, debug.
        assert_eq!(command("ctrl+f", e).as_deref(), Some("editor.find"));
        assert_eq!(command("f5", None).as_deref(), Some("debug.continue"));
    }

    #[test]
    fn lookup_last_definition_wins_and_carries_args() {
        let km = Keymap::defaults();
        let b = km
            .lookup(
                &ev(KeyCode::Char('N'), KeyModifiers::ALT | KeyModifiers::SHIFT),
                Some("editor"),
            )
            .unwrap();
        assert_eq!(b.command.as_str(), "palette.open");
        assert_eq!(b.args, vec!["@".to_string()]);
        // Ctrl+E is recent files in the editor only: the shell keeps it.
        let ctrl_e = ev(KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert_eq!(
            km.lookup(&ctrl_e, Some("editor")).unwrap().command.as_str(),
            "goto.file"
        );
        assert!(km.lookup(&ctrl_e, Some("terminal")).is_none());
        assert_eq!(
            km.lookup(&ev(KeyCode::F(2), KeyModifiers::NONE), None)
                .unwrap()
                .command
                .as_str(),
            "problems.next"
        );
    }

    #[test]
    fn quit_moves_out_of_the_editor_and_jump_keys_are_ctrl_alt_arrows() {
        let km = Keymap::defaults();
        let cmd = |code, mods, context| {
            km.lookup(&ev(code, mods), context)
                .map(|b| b.command.0.clone())
        };
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
        assert_eq!(
            cmd(KeyCode::Char('q'), KeyModifiers::CONTROL, None).as_deref(),
            Some("app.quit")
        );
        assert_eq!(
            cmd(KeyCode::Char('q'), KeyModifiers::CONTROL, Some("editor")).as_deref(),
            Some("editor.hover")
        );
        assert_eq!(
            cmd(
                KeyCode::Char('q'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                Some("editor")
            )
            .as_deref(),
            Some("app.quit")
        );
        assert_eq!(
            cmd(KeyCode::Char('q'), KeyModifiers::ALT, Some("editor")).as_deref(),
            Some("app.quit")
        );
        assert_eq!(
            cmd(KeyCode::Left, ctrl_alt, Some("editor")).as_deref(),
            Some("nav.back")
        );
        assert_eq!(
            cmd(KeyCode::Right, ctrl_alt, None).as_deref(),
            Some("nav.forward")
        );
        assert_eq!(
            cmd(KeyCode::Left, KeyModifiers::ALT | KeyModifiers::SHIFT, None).as_deref(),
            Some("focus.left")
        );
        assert_eq!(
            cmd(KeyCode::Char('b'), KeyModifiers::CONTROL, Some("editor")).as_deref(),
            Some("lsp.goto_definition")
        );
        assert_eq!(
            cmd(KeyCode::Enter, KeyModifiers::CONTROL, Some("editor")).as_deref(),
            Some("editor.open_url")
        );
        assert_eq!(
            cmd(KeyCode::F(7), KeyModifiers::ALT, Some("editor")).as_deref(),
            Some("lsp.references")
        );
        assert_eq!(
            cmd(KeyCode::F(2), KeyModifiers::SHIFT, None).as_deref(),
            Some("problems.prev")
        );
    }

    #[test]
    fn editor_tab_keys_are_editor_scoped_and_ctrl_f4_keeps_the_pane_close_elsewhere() {
        let km = Keymap::defaults();
        let cmd = |code, mods, context| {
            km.lookup(&ev(code, mods), context)
                .map(|b| b.command.0.clone())
        };
        let ctrl = KeyModifiers::CONTROL;
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(
            cmd(KeyCode::F(4), ctrl, Some("editor")).as_deref(),
            Some("editor.close_tab")
        );
        assert_eq!(
            cmd(KeyCode::F(4), ctrl, Some("git")).as_deref(),
            Some("pane.close")
        );
        assert_eq!(
            cmd(KeyCode::F(4), ctrl, None).as_deref(),
            Some("pane.close")
        );
        assert_eq!(
            cmd(KeyCode::Tab, ctrl, Some("editor")).as_deref(),
            Some("editor.next_tab")
        );
        assert_eq!(
            cmd(KeyCode::Tab, ctrl_shift, Some("editor")).as_deref(),
            Some("editor.prev_tab")
        );
        assert_eq!(
            cmd(KeyCode::BackTab, ctrl_shift, Some("editor")).as_deref(),
            Some("editor.prev_tab"),
            "a terminal reports Ctrl+Shift+Tab as BackTab"
        );
        assert_eq!(cmd(KeyCode::Tab, ctrl, Some("terminal")), None);
    }

    #[test]
    fn language_keys_are_editor_bindings() {
        let km = Keymap::defaults();
        let cmd = |code, mods| {
            km.lookup(&ev(code, mods), Some("editor"))
                .map(|b| b.command.0.clone())
        };
        assert_eq!(
            cmd(KeyCode::Char(' '), KeyModifiers::CONTROL).as_deref(),
            Some("editor.complete"),
            "Ctrl+Space"
        );
        assert_eq!(
            cmd(KeyCode::Char('@'), KeyModifiers::CONTROL).as_deref(),
            Some("editor.complete"),
            "Ctrl+@ is NUL on some terminals"
        );
        assert_eq!(
            cmd(KeyCode::F(6), KeyModifiers::SHIFT).as_deref(),
            Some("lsp.rename")
        );
        assert_eq!(
            cmd(
                KeyCode::Char('l'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )
            .as_deref(),
            Some("lsp.format")
        );
        assert_eq!(
            cmd(KeyCode::Enter, KeyModifiers::ALT).as_deref(),
            Some("lsp.code_action")
        );
        assert!(km
            .lookup(&ev(KeyCode::Char(' '), KeyModifiers::CONTROL), None)
            .is_none());
    }

    #[test]
    fn multi_cursor_keys_are_scoped_and_vscode_adds_select_all() {
        let command = |map: &Keymap, key: &str, context: Option<&str>| {
            let chord = Chord::parse(key).unwrap();
            map.lookup(&ev(chord.code, chord.mods), context)
                .map(|binding| binding.command.0.clone())
        };
        let defaults = Keymap::defaults();
        for context in ["editor", "sql", "settings"] {
            assert_eq!(
                command(&defaults, "alt+j", Some(context)).as_deref(),
                Some("editor.cursor_next_match")
            );
            assert_eq!(
                command(&defaults, "alt+shift+j", Some(context)).as_deref(),
                Some("editor.cursor_remove_last")
            );
            assert_eq!(
                command(&defaults, "ctrl+alt+shift+j", Some(context)).as_deref(),
                Some("editor.cursor_all_matches")
            );
            assert_eq!(
                command(&defaults, "ctrl+shift+up", Some(context)).as_deref(),
                Some("editor.cursor_above")
            );
            assert_eq!(
                command(&defaults, "ctrl+shift+down", Some(context)).as_deref(),
                Some("editor.cursor_below")
            );
        }
        assert_eq!(command(&defaults, "alt+j", None), None);
        let vscode = Keymap::vscode();
        for context in ["editor", "sql", "settings"] {
            assert_eq!(
                command(&vscode, "ctrl+shift+l", Some(context)).as_deref(),
                Some("editor.cursor_all_matches")
            );
        }
        let uppercase = ev(
            KeyCode::Char('J'),
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT,
        );
        assert_eq!(
            defaults
                .lookup(&uppercase, Some("editor"))
                .map(|binding| binding.command.as_str()),
            Some("editor.cursor_all_matches")
        );
    }

    #[test]
    fn defaults_cover_spec_keys() {
        let km = Keymap::defaults();
        let cmd = |code, mods| {
            km.lookup(&ev(code, mods), None)
                .map(|b| b.command.0.clone())
        };
        assert_eq!(
            cmd(KeyCode::PageUp, KeyModifiers::ALT).as_deref(),
            Some("tab.prev")
        );
        assert_eq!(
            cmd(KeyCode::F(12), KeyModifiers::ALT).as_deref(),
            Some("panel.toggle_terminal")
        );
        assert_eq!(
            cmd(
                KeyCode::Char('a'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )
            .as_deref(),
            Some("palette.open")
        );
        assert_eq!(
            cmd(
                KeyCode::Char('\\'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )
            .as_deref(),
            Some("pane.split_right")
        );
        assert_eq!(km.chord_for("app.quit").as_deref(), Some("Ctrl+Q"));
    }

    #[test]
    fn merge_toml_overrides_and_unbinds() {
        let mut km = Keymap::defaults();
        km.merge_toml(
            r#"
            [[bind]]
            key = "ctrl+shift+a"
            command = "goto.file"

            [[bind]]
            key = "ctrl+q"
            command = ""

            [[bind]]
            key = "ctrl+k"
            command = "editor.delete_line"
            when = "editor"
            "#,
        )
        .unwrap();
        let cmd = |km: &Keymap, code, mods, ctx| {
            km.lookup(&ev(code, mods), ctx).map(|b| b.command.0.clone())
        };
        let ca = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(
            cmd(&km, KeyCode::Char('a'), ca, None).as_deref(),
            Some("goto.file")
        );
        assert_eq!(
            cmd(&km, KeyCode::Char('q'), KeyModifiers::CONTROL, None),
            None
        );
        assert_eq!(
            cmd(
                &km,
                KeyCode::Char('k'),
                KeyModifiers::CONTROL,
                Some("editor")
            )
            .as_deref(),
            Some("editor.delete_line")
        );
    }

    #[test]
    fn merge_toml_reports_bad_input() {
        let mut km = Keymap::defaults();
        assert!(km
            .merge_toml("[[bind]]\nkey = \"ctrl+??\"\ncommand = \"x\"\n")
            .is_err());
        assert!(km.merge_toml("this is not toml = = =").is_err());
        assert!(km.merge_toml("").is_ok());
    }

    #[test]
    fn release_events_are_not_special() {
        // Chords are built from the code and modifiers only, independent of the event kind.
        let mut key = ev(KeyCode::Char('q'), KeyModifiers::CONTROL);
        key.kind = KeyEventKind::Release;
        assert_eq!(Chord::from_event(&key), Chord::parse("ctrl+q").unwrap());
    }
}

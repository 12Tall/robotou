//! Key chords, `when` contexts, the default key table and user overrides from TOML.

use std::fmt;
use std::path::PathBuf;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;
use thiserror::Error;

use crate::command::CommandId;

/// An exact Ctrl+letter shortcut, excluding AltGr and Shift combinations.
pub fn control(key: &KeyEvent, letter: char) -> bool {
    key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char(letter)
}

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
            // Legacy terminals encode Ctrl+Space as NUL (Ctrl+@).
            KeyCode::Char('@') if mods == KeyModifiers::CONTROL => KeyCode::Char(' '),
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
            KeyCode::Char(' ') => f.write_str("Space"),
            KeyCode::Char('+') => f.write_str("Plus"),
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
    user: bool,
}

impl Binding {
    /// A user command takes precedence over normal pane input.
    pub fn overrides_pane_key(&self) -> bool {
        self.user && self.command.as_str() != "pane.key"
    }

    /// Match an action including its arguments. The Git shortcuts open the
    /// same prompt or confirmation as the corresponding menu items.
    pub fn matches_action(&self, id: &str, args: &[&str]) -> bool {
        let command = self.command.as_str();
        if command == id && self.args == args {
            return true;
        }
        match (id, command) {
            ("git.commit" | "git.commit_prompt", "git.commit" | "git.commit_prompt") => {
                (args.is_empty() || args == ["--prompt"])
                    && (self.args.is_empty() || self.args == ["--prompt"])
            }
            ("git.push", "git.push") => {
                (args.is_empty() || args == ["--confirm"])
                    && (self.args.is_empty() || self.args == ["--confirm"])
            }
            _ => false,
        }
    }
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
        add(&mut km, "alt+pageup", "tab.prev");
        add(&mut km, "alt+pagedown", "tab.next");
        // JetBrains' tool windows: again hides the one that is focused.
        add(&mut km, "alt+1", "panel.toggle_files");
        add(&mut km, "alt+2", "sessions.open");
        add(&mut km, "alt+3", "project.find --focus-last");
        add(&mut km, "alt+4", "panel.toggle_terminal");
        add(&mut km, "alt+5", "debug.open");
        add(&mut km, "alt+6", "problems.open");
        add(&mut km, "alt+8", "panel.toggle_db");
        add(&mut km, "alt+9", "panel.toggle_git");
        add(&mut km, "alt+0", "panel.toggle_agent");
        add(&mut km, "ctrl+shift+f12", "panel.hide_all");
        // The menus of the top row: File, Edit, View, Go, Run (Alt+R is the find bar's), Help, Sessions.
        for (n, letter) in ['f', 'e', 'v', 'g', 'u', 'h', 'i'].into_iter().enumerate() {
            add(&mut km, &format!("alt+{letter}"), &format!("menu.bar {n}"));
        }
        // Keys the shell owns even though they are shortcuts in other panes.
        for key in [
            "alt+f",
            "alt+d",
            "alt+u",
            "ctrl+q",
            "ctrl+k",
            "ctrl+shift+k",
        ] {
            km.push_parsed(key, "pane.key", Some("terminal"))
                .expect("built-in key table must parse");
        }
        km.push_parsed("ctrl+space", "term.complete", Some("terminal"))
            .expect("built-in key table must parse");
        // The git panel keeps the shortcuts it handled before the global additions.
        for (key, command) in [
            ("ctrl+k", "git.commit --prompt"),
            ("ctrl+shift+k", "git.push"),
        ] {
            km.push_parsed(key, command, Some("git"))
                .expect("built-in key table must parse");
        }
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
            add(
                &mut km,
                &format!("ctrl+alt+shift+{key}"),
                &format!("pane.resize {dir}"),
            );
        }
        add(&mut km, "ctrl+alt+\\", "pane.split_right");
        add(&mut km, "ctrl+alt+-", "pane.split_down");
        add(&mut km, "ctrl+f4", "pane.close");
        add(&mut km, "alt+z", "pane.zoom");
        add(&mut km, "shift+f10", "context.open");
        #[cfg(feature = "image-clipboard")]
        add(&mut km, "ctrl+alt+a", "screen.capture");
        add(&mut km, "alt+a", "palette.open");
        add(&mut km, "alt+n", "goto.file");
        add(&mut km, "ctrl+shift+f", "project.find");
        add(&mut km, "alt+shift+r", "project.replace");
        add(&mut km, "alt+shift+n", "palette.open @");
        for (key, command) in [
            ("ctrl+c", "files.copy"),
            ("ctrl+x", "files.cut"),
            ("ctrl+v", "files.paste"),
            ("ctrl+shift+c", "files.copy_path"),
            ("alt+enter", "files.properties"),
        ] {
            km.push_parsed(key, command, Some("files"))
                .expect("file shortcuts must parse");
        }
        add(&mut km, "alt+o", "workspace.pick");
        add(&mut km, "alt+shift+pageup", "session.prev");
        add(&mut km, "alt+shift+pagedown", "session.next");
        add(&mut km, "alt+d", "changes.show");
        add(&mut km, "alt+shift+t", "term.new");
        add(&mut km, "alt+shift+c", "ssh.connect");
        add(&mut km, "alt+shift+a", "agent.new_chat");
        add(&mut km, "ctrl+k", "git.commit --prompt");
        add(&mut km, "ctrl+shift+k", "git.push --confirm");
        add(&mut km, "alt+m", "messages.show");
        add(&mut km, "alt+shift+m", "messages.dismiss");
        add(&mut km, "alt+k", "keys.show");
        add(&mut km, "alt+s", "sync.now");
        // A data view owns refresh. Keep debugger and diagnostic shortcuts
        // available elsewhere, and let explicit user bindings take priority.
        for scope in [
            "calendar",
            "todo",
            "contacts",
            "memo",
            "files",
            "git",
            "history",
            "db",
            "preview",
            "browser",
            "sessions",
            "messages",
            "settings",
            "mail",
            "mailpanel",
        ] {
            km.push_parsed("f5", "pane.key", Some(scope))
                .expect("refresh key");
        }
        for scope in ["files", "sessions"] {
            km.push_parsed("f2", "pane.key", Some(scope))
                .expect("rename key");
        }
        add(&mut km, "ctrl+alt+s", "session.save");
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
        add(&mut km, "f8", "problems.next");
        // Mail owns its existing confirmation shortcut when composing.
        for scope in ["mail", "mailpanel"] {
            km.push_parsed("f8", "pane.key", Some(scope))
                .expect("mail key");
        }
        add(&mut km, "shift+f8", "problems.prev");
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
            ("f2", "lsp.rename"),
            ("ctrl+alt+l", "lsp.format"),
            ("alt+enter", "lsp.code_action"),
            ("ctrl+f4", "editor.close_tab"),
            ("ctrl+enter", "editor.open_url"),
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

    /// The key table for `jetbrains` (default), `mac` or `vscode`. Unknown names return None.
    pub fn preset(name: &str) -> Option<Keymap> {
        Self::preset_from(name, Keymap::defaults())
    }

    /// Applies a preset to a supplied default layer. Callers may add contributed defaults before
    /// preset removals and user overrides are applied.
    pub fn preset_from(name: &str, mut defaults: Keymap) -> Option<Keymap> {
        match name.trim().to_ascii_lowercase().as_str() {
            "" | "jetbrains" | "intellij" => Some(defaults),
            // The keyboard can be on the far side of SSH. Never infer it from the build OS.
            "mac" => {
                defaults
                    .push_parsed("f12", "keys.prefix", None)
                    .expect("Mac prefix");
                Some(defaults)
            }
            "vscode" | "vs code" | "code" => {
                defaults.apply_vscode();
                Some(defaults)
            }
            _ => None,
        }
    }

    /// VS Code's keys over the built-in table: the JetBrains keys that mean something else
    /// there are removed. The terminal keeps the shell's Ctrl+B, Ctrl+P and Ctrl+W.
    pub fn vscode() -> Self {
        let mut km = Keymap::defaults();
        km.apply_vscode();
        km
    }

    fn apply_vscode(&mut self) {
        let km = self;
        let global: &[&str] = &[
            "alt+q",
            "alt+a",
            "ctrl+shift+n",
            "alt+n",
            "ctrl+alt+shift+n",
            "alt+shift+n",
            "alt+1",
            "alt+2",
            "alt+3",
            "alt+4",
            "alt+5",
            "alt+6",
            "alt+7",
            "alt+8",
            "alt+9",
            "alt+0",
            "alt+shift+a",
            "ctrl+shift+r",
            "ctrl+shift+k",
            "alt+z",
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
            "ctrl+f4",
            "alt+enter",
            "ctrl+alt+l",
            "ctrl+r",
            "ctrl+q",
        ] {
            km.unbind(key, Some("editor"));
        }
        km.unbind("ctrl+q", Some("terminal"));
        for scope in ["editor", "settings", "sql"] {
            km.unbind("ctrl+alt+shift+j", Some(scope));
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
            ("ctrl+shift+p", "palette.open"),
            ("ctrl+shift+o", "palette.open @"),
            ("ctrl+`", "panel.toggle_terminal"),
            ("ctrl+b", "panel.toggle_files"),
            ("ctrl+shift+g", "panel.toggle_git"),
            ("ctrl+shift+m", "problems.open"),
            ("ctrl+q", "app.quit"),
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
            user: false,
        });
        Ok(())
    }

    fn push_user_parsed(
        &mut self,
        key: &str,
        command: &str,
        when: Option<&str>,
    ) -> Result<(), KeymapError> {
        self.push_parsed(key, command, when)?;
        if let Some(binding) = self.bindings.last_mut() {
            binding.user = true;
        }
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
                next.push_user_parsed(&entry.key, &entry.command, entry.when.as_deref())?;
            }
        }
        *self = next;
        Ok(())
    }

    /// Finds the binding for a key press in the pane context `context` (the focused pane's
    /// `PaneKind::context`, or `None`). User pane bindings beat user global bindings, which beat
    /// built-in pane and global bindings; among equal candidates the last defined wins.
    pub fn lookup(&self, key: &KeyEvent, context: Option<&str>) -> Option<&Binding> {
        self.resolve(Chord::from_event(key), context)
    }

    fn resolve(&self, chord: Chord, context: Option<&str>) -> Option<&Binding> {
        self.bindings
            .iter()
            .enumerate()
            .filter(|(_, binding)| {
                binding.chord == chord
                    && match (&binding.when, context) {
                        (None, _) => true,
                        (Some(when), Some(context)) => when.0 == context,
                        (Some(_), None) => false,
                    }
            })
            .max_by_key(|(at, binding)| {
                let scoped = binding.when.is_some();
                (u8::from(binding.user) * 2 + u8::from(scoped), *at)
            })
            .map(|(_, binding)| binding)
    }

    fn active(&self, binding: &Binding, context: Option<&str>) -> bool {
        self.resolve(
            binding.chord,
            context.or_else(|| binding.when.as_ref().map(|w| w.0.as_str())),
        )
        .is_some_and(|winner| std::ptr::eq(winner, binding))
    }

    /// Pick a working shortcut for an action. With no focused context, check each
    /// binding in its own scope, as in the full shortcut reference.
    pub fn preferred_binding(
        &self,
        context: Option<&str>,
        matches: impl Fn(&Binding) -> bool,
    ) -> Option<&Binding> {
        self.bindings
            .iter()
            .enumerate()
            .filter(|(_, b)| matches(b) && self.active(b, context))
            .min_by_key(|(index, b)| {
                // Preserve the preset's primary key, but prefer the user's most
                // recent binding, especially one specific to this pane.
                let order = if b.user { usize::MAX - *index } else { *index };
                (!b.user, b.when.is_some() != context.is_some(), order)
            })
            .map(|(_, b)| b)
    }

    /// Active bindings grouped for `keys.show`. An overridden binding is left out, and every
    /// user binding follows the topic of its command.
    pub fn grouped_bindings(&self) -> Vec<(&'static str, Vec<&Binding>)> {
        const TOPICS: [&str; 9] = [
            "Panels",
            "Search",
            "Files and editing",
            "Code",
            "Git",
            "Debugging",
            "Terminal and hosts",
            "Panes and tabs",
            "Robotou",
        ];
        let active: Vec<_> = self
            .bindings
            .iter()
            .filter(|b| self.active(b, None))
            .collect();
        TOPICS
            .into_iter()
            .map(|topic| {
                let bindings = active
                    .iter()
                    .copied()
                    .filter(|binding| binding_topic(binding) == topic)
                    .collect();
                (topic, bindings)
            })
            .collect()
    }

    /// Primary shortcut for a command family, including variants such as
    /// project.find --focus-last. Use an exact action for a particular menu item.
    pub fn chord_for(&self, command: &str) -> Option<String> {
        self.preferred_binding(None, |b| b.command.as_str() == command)
            .map(|b| b.chord.to_string())
    }
}

fn binding_topic(binding: &Binding) -> &'static str {
    let command = binding.command.as_str();
    if binding
        .when
        .as_ref()
        .is_some_and(|when| when.0 == "terminal")
        && command == "pane.key"
    {
        "Terminal and hosts"
    } else if command.starts_with("panel.") {
        "Panels"
    } else if matches!(
        command,
        "goto.file"
            | "palette.open"
            | "project.find"
            | "project.replace"
            | "editor.find"
            | "editor.replace"
            | "editor.find_next"
            | "editor.find_prev"
    ) {
        "Search"
    } else if command.starts_with("git.") {
        "Git"
    } else if command.starts_with("debug.") || command.starts_with("problems.") {
        "Debugging"
    } else if command.starts_with("lsp.")
        || matches!(
            command,
            "editor.complete" | "editor.hover" | "editor.goto_line"
        )
    {
        "Code"
    } else if command.starts_with("term.")
        || command.starts_with("remote.")
        || command.starts_with("ssh.")
        || command.starts_with("sessions.")
    {
        "Terminal and hosts"
    } else if command.starts_with("pane.")
        || command.starts_with("focus.")
        || command.starts_with("tab.")
        || command.starts_with("subtab.")
        || command.starts_with("stack.")
    {
        "Panes and tabs"
    } else if command.starts_with("editor.")
        || command.starts_with("files.")
        || command == "changes.show"
    {
        "Files and editing"
    } else {
        "Robotou"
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
        for name in ["ctrl+space", "ctrl+plus"] {
            let chord = Chord::parse(name).unwrap();
            assert_eq!(Chord::parse(&chord.to_string()).unwrap(), chord);
        }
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
        assert_eq!(command("f1", None), None);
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
        assert_eq!(command("alt+left", e).as_deref(), Some("subtab.prev"));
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
        let ctrl_e = ev(KeyCode::Char('e'), KeyModifiers::CONTROL);
        assert!(km.lookup(&ctrl_e, Some("editor")).is_none());
        assert!(km.lookup(&ctrl_e, Some("terminal")).is_none());
        assert_eq!(
            km.lookup(&ev(KeyCode::F(8), KeyModifiers::NONE), None)
                .unwrap()
                .command
                .as_str(),
            "problems.next"
        );
    }

    #[test]
    fn shared_shortcuts_own_their_panes_and_allow_user_overrides() {
        let mut km = Keymap::defaults();
        let event = |key: &str| {
            let chord = Chord::parse(key).unwrap();
            ev(chord.code, chord.mods)
        };
        for scope in [
            "calendar",
            "todo",
            "contacts",
            "memo",
            "files",
            "git",
            "history",
            "db",
            "preview",
            "browser",
            "sessions",
            "messages",
            "settings",
            "mail",
            "mailpanel",
        ] {
            for (key, command) in [
                ("f5", "pane.key"),
                ("alt+k", "keys.show"),
                ("alt+s", "sync.now"),
            ] {
                assert_eq!(
                    km.lookup(&event(key), Some(scope))
                        .unwrap()
                        .command
                        .as_str(),
                    command,
                    "{scope} {key}"
                );
            }
        }
        for key in ["ctrl+shift+a", "ctrl+shift+n", "ctrl+shift+r", "alt+f12"] {
            assert!(km.lookup(&event(key), None).is_none(), "{key}");
        }
        km.merge_toml("[[bind]]\nkey='f5'\nwhen='files'\ncommand='palette.open'")
            .unwrap();
        assert_eq!(
            km.lookup(&ev(KeyCode::F(5), KeyModifiers::NONE), Some("files"))
                .unwrap()
                .command
                .as_str(),
            "palette.open"
        );
    }

    #[test]
    fn ctrl_q_stays_in_the_pane_and_jump_keys_are_ctrl_alt_arrows() {
        let km = Keymap::defaults();
        let cmd = |code, mods, context| {
            km.lookup(&ev(code, mods), context)
                .map(|b| b.command.0.clone())
        };
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
        assert_eq!(cmd(KeyCode::Char('q'), KeyModifiers::CONTROL, None), None);
        assert_eq!(
            cmd(KeyCode::Char('q'), KeyModifiers::CONTROL, Some("files")),
            None
        );
        assert_eq!(
            cmd(KeyCode::Char('q'), KeyModifiers::CONTROL, Some("editor")).as_deref(),
            Some("editor.hover")
        );
        assert_eq!(
            cmd(KeyCode::Char('q'), KeyModifiers::CONTROL, Some("terminal")).as_deref(),
            Some("pane.key")
        );
        assert_eq!(
            cmd(
                KeyCode::Char('q'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                Some("editor")
            ),
            None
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
            cmd(KeyCode::F(8), KeyModifiers::SHIFT, None).as_deref(),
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
        assert_eq!(cmd(KeyCode::Tab, ctrl, Some("editor")), None);
        assert_eq!(cmd(KeyCode::BackTab, ctrl_shift, Some("editor")), None);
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
            cmd(KeyCode::F(2), KeyModifiers::NONE).as_deref(),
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
            cmd(KeyCode::Char('4'), KeyModifiers::ALT).as_deref(),
            Some("panel.toggle_terminal")
        );
        assert_eq!(
            cmd(KeyCode::Char('a'), KeyModifiers::ALT).as_deref(),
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
        assert_eq!(km.chord_for("app.quit").as_deref(), Some("Alt+Q"));
    }

    #[test]
    fn hints_choose_the_new_primary_shortcuts() {
        let km = Keymap::defaults();
        for (command, key) in [
            ("sessions.open", "Alt+2"),
            ("project.find", "Alt+3"),
            ("panel.toggle_terminal", "Alt+4"),
            ("term.new", "Alt+Shift+T"),
            ("ssh.connect", "Alt+Shift+C"),
            ("agent.new_chat", "Alt+Shift+A"),
            ("project.replace", "Alt+Shift+R"),
            ("git.commit", "Ctrl+K"),
            ("git.push", "Ctrl+Shift+K"),
            ("pane.zoom", "Alt+Z"),
            ("messages.show", "Alt+M"),
            ("keys.show", "Alt+K"),
            ("app.quit", "Alt+Q"),
        ] {
            assert_eq!(km.chord_for(command).as_deref(), Some(key), "{command}");
        }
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

    fn command(km: &Keymap, key: &str, context: &str) -> Option<String> {
        let chord = Chord::parse(key).unwrap();
        km.lookup(&ev(chord.code, chord.mods), Some(context))
            .map(|binding| {
                std::iter::once(binding.command.as_str())
                    .chain(binding.args.iter().map(String::as_str))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
    }

    #[test]
    fn new_jetbrains_shortcuts_apply_in_editor_terminal_and_panels() {
        let km = Keymap::defaults();
        let cases = [
            ("alt+2", "sessions.open"),
            ("alt+3", "project.find --focus-last"),
            ("alt+4", "panel.toggle_terminal"),
            ("alt+shift+t", "term.new"),
            ("alt+shift+c", "ssh.connect"),
            ("alt+shift+a", "agent.new_chat"),
            ("alt+shift+r", "project.replace"),
            ("ctrl+k", "git.commit --prompt"),
            ("ctrl+shift+k", "git.push --confirm"),
            ("alt+z", "pane.zoom"),
            ("alt+m", "messages.show"),
            ("alt+k", "keys.show"),
        ];
        for context in ["editor", "files"] {
            for (key, wanted) in cases {
                assert_eq!(
                    command(&km, key, context).as_deref(),
                    Some(wanted),
                    "{key} in {context}"
                );
            }
        }
        for key in ["ctrl+k", "ctrl+shift+k"] {
            assert_eq!(
                command(&km, key, "terminal").as_deref(),
                Some("pane.key"),
                "{key}"
            );
        }
        for (key, wanted) in cases
            .into_iter()
            .filter(|(key, _)| !key.starts_with("ctrl+k") && *key != "ctrl+shift+k")
        {
            assert_eq!(
                command(&km, key, "terminal").as_deref(),
                Some(wanted),
                "{key} in terminal"
            );
        }
        for (key, elsewhere) in [("alt+d", "changes.show"), ("alt+u", "menu.bar 4")] {
            assert_eq!(
                command(&km, key, "terminal").as_deref(),
                Some("pane.key"),
                "{key}"
            );
            assert_eq!(
                command(&km, key, "files").as_deref(),
                Some(elsewhere),
                "{key} outside terminal"
            );
        }
    }

    #[test]
    fn shifted_alt_letters_match_both_terminal_event_forms() {
        for (preset, km) in [
            ("jetbrains", Keymap::defaults()),
            ("vscode", Keymap::vscode()),
        ] {
            for (letter, wanted) in [
                ('T', Some("term.new")),
                ('C', Some("ssh.connect")),
                ('A', (preset == "jetbrains").then_some("agent.new_chat")),
                ('R', Some("project.replace")),
            ] {
                let enhanced = ev(
                    KeyCode::Char(letter.to_ascii_lowercase()),
                    KeyModifiers::ALT | KeyModifiers::SHIFT,
                );
                let legacy = ev(KeyCode::Char(letter), KeyModifiers::ALT);
                for context in ["editor", "terminal", "files"] {
                    for event in [enhanced, legacy] {
                        assert_eq!(
                            km.lookup(&event, Some(context))
                                .map(|binding| binding.command.as_str()),
                            wanted,
                            "{preset} Alt+Shift+{letter} in {context}"
                        );
                    }
                }
            }
            assert_eq!(
                command(&km, "alt+t", "editor").as_deref(),
                Some("subtab.new")
            );
        }
    }

    #[test]
    fn unenhanced_ctrl_shift_letters_keep_the_safe_ctrl_action() {
        let km = Keymap::defaults();
        assert_eq!(
            command(&km, "ctrl+k", "editor").as_deref(),
            Some("git.commit --prompt")
        );
        assert_eq!(
            command(&km, "ctrl+r", "editor").as_deref(),
            Some("editor.replace")
        );
        assert_eq!(
            command(&km, "ctrl+k", "terminal").as_deref(),
            Some("pane.key")
        );
        assert_eq!(command(&km, "ctrl+r", "terminal"), None);
    }

    #[test]
    fn vscode_keeps_its_clashes_and_gets_the_other_new_shortcuts() {
        let km = Keymap::vscode();
        for context in ["editor", "terminal", "files"] {
            for key in ["alt+2", "alt+3", "alt+4"] {
                assert_eq!(command(&km, key, context), None, "{key} in {context}");
            }
        }
        assert_eq!(
            command(&km, "ctrl+q", "editor").as_deref(),
            Some("app.quit")
        );
        assert_eq!(command(&km, "ctrl+q", "files").as_deref(), Some("app.quit"));
        assert_eq!(
            command(&km, "ctrl+q", "terminal").as_deref(),
            Some("app.quit")
        );
        assert_eq!(
            command(&km, "ctrl+k", "editor").as_deref(),
            Some("editor.hover")
        );
        assert_eq!(
            command(&km, "ctrl+k", "files").as_deref(),
            Some("git.commit --prompt")
        );
        assert_eq!(
            command(&km, "ctrl+k", "terminal").as_deref(),
            Some("pane.key")
        );
        for key in ["alt+shift+a", "ctrl+shift+r", "ctrl+shift+k", "alt+z"] {
            assert_eq!(command(&km, key, "files"), None, "{key}");
        }
        for (key, wanted) in [
            ("alt+shift+t", "term.new"),
            ("alt+shift+c", "ssh.connect"),
            ("alt+shift+r", "project.replace"),
            ("alt+m", "messages.show"),
            ("alt+k", "keys.show"),
        ] {
            for context in ["editor", "terminal", "files"] {
                assert_eq!(
                    command(&km, key, context).as_deref(),
                    Some(wanted),
                    "{key} in {context}"
                );
            }
        }
        assert_eq!(command(&km, "alt+k", "git").as_deref(), Some("keys.show"));
        assert_eq!(
            command(&km, "ctrl+shift+k", "git").as_deref(),
            Some("git.push")
        );
    }

    #[test]
    fn no_preset_binds_a_chord_twice_in_one_scope() {
        for (name, km) in [
            ("jetbrains", Keymap::defaults()),
            ("vscode", Keymap::vscode()),
        ] {
            let mut seen = std::collections::HashSet::new();
            for binding in km.bindings {
                assert!(
                    seen.insert((binding.chord, binding.when.clone())),
                    "{name}: {} is bound twice in {:?}",
                    binding.chord,
                    binding.when
                );
            }
        }
    }

    fn config_key(chord: Chord) -> String {
        let mut parts = Vec::new();
        if chord.mods.contains(KeyModifiers::CONTROL) {
            parts.push("ctrl".to_string());
        }
        if chord.mods.contains(KeyModifiers::ALT) {
            parts.push("alt".to_string());
        }
        if chord.mods.contains(KeyModifiers::SHIFT) {
            parts.push("shift".to_string());
        }
        parts.push(match chord.code {
            KeyCode::Char(' ') => "space".into(),
            KeyCode::Char('+') => "plus".into(),
            KeyCode::Char('-') => "minus".into(),
            KeyCode::Char('\\') => "backslash".into(),
            KeyCode::Char(c) => c.to_string(),
            KeyCode::Left => "left".into(),
            KeyCode::Right => "right".into(),
            KeyCode::Up => "up".into(),
            KeyCode::Down => "down".into(),
            KeyCode::Home => "home".into(),
            KeyCode::End => "end".into(),
            KeyCode::PageUp => "pageup".into(),
            KeyCode::PageDown => "pagedown".into(),
            KeyCode::Enter => "enter".into(),
            KeyCode::Esc => "esc".into(),
            KeyCode::Tab | KeyCode::BackTab => "tab".into(),
            KeyCode::Backspace => "backspace".into(),
            KeyCode::Delete => "delete".into(),
            KeyCode::Insert => "insert".into(),
            KeyCode::F(n) => format!("f{n}"),
            other => panic!("no config spelling for {other:?}"),
        });
        parts.join("+")
    }

    #[test]
    fn a_user_global_binding_beats_every_builtin_key_in_every_pane() {
        let contexts = [
            "editor",
            "files",
            "git",
            "terminal",
            "agent",
            "problems",
            "usages",
            "replace",
            "browser",
            "sql",
            "db",
            "settings",
            "debug",
            "sessions",
            "otp",
            "mail",
            "mailpanel",
        ];
        for (preset, original) in [
            ("jetbrains", Keymap::defaults()),
            ("vscode", Keymap::vscode()),
        ] {
            let chords: std::collections::HashSet<Chord> = original
                .bindings
                .iter()
                .map(|binding| binding.chord)
                .collect();
            for chord in chords {
                let key = config_key(chord);
                let mut keymap = original.clone();
                keymap
                    .merge_toml(&format!(
                        "[[bind]]\nkey={key:?}\ncommand='plugin.user.command'"
                    ))
                    .unwrap();
                let event = ev(chord.code, chord.mods);
                for context in contexts {
                    assert_eq!(
                        keymap
                            .lookup(&event, Some(context))
                            .map(|binding| binding.command.as_str()),
                        Some("plugin.user.command"),
                        "{preset} {key} in {context}"
                    );
                }
            }
        }
    }

    #[test]
    fn shortcut_reference_respects_user_priority_across_scopes() {
        let mut km = Keymap::defaults();
        km.merge_toml(
            r#"
            [[bind]]
            key = "f5"
            command = "keys.show"
            [[bind]]
            key = "f5"
            command = "sync.now"
            when = "todo"
            "#,
        )
        .unwrap();
        let rows: Vec<_> = km
            .grouped_bindings()
            .into_iter()
            .flat_map(|(_, rows)| rows)
            .filter(|b| b.chord.code == KeyCode::F(5) && b.chord.mods.is_empty())
            .collect();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert!(matches!(row.command.as_str(), "keys.show" | "sync.now"));
        }
        assert_eq!(km.chord_for("keys.show").as_deref(), Some("F5"));
        assert!(km
            .preferred_binding(Some("todo"), |b| b.matches_action("keys.show", &[]))
            .is_some_and(|b| b.chord.to_string() == "Alt+K"));
    }

    #[test]
    fn grouped_bindings_list_each_active_binding_once() {
        let mut km = Keymap::defaults();
        km.merge_toml(
            "[[bind]]\nkey='alt+m'\ncommand='plugin.demo.messages'\n\
             [[bind]]\nkey='ctrl+x'\ncommand='plugin.demo.editor'\nwhen='editor'",
        )
        .unwrap();
        let grouped = km.grouped_bindings();
        assert_eq!(
            grouped
                .iter()
                .map(|(_, bindings)| bindings.len())
                .sum::<usize>(),
            km.bindings.len() - 1,
            "the overridden Alt+M binding is omitted",
        );
        let listed: std::collections::HashSet<*const Binding> = grouped
            .iter()
            .flat_map(|(_, bindings)| bindings.iter().map(|binding| *binding as *const Binding))
            .collect();
        assert_eq!(listed.len(), km.bindings.len() - 1);
        let robotou = &grouped
            .iter()
            .find(|(topic, _)| *topic == "Robotou")
            .unwrap()
            .1;
        let own = robotou
            .iter()
            .find(|binding| binding.command.as_str() == "plugin.demo.messages")
            .unwrap();
        assert!(own.when.is_none());
        let editor = robotou
            .iter()
            .find(|binding| binding.command.as_str() == "plugin.demo.editor")
            .unwrap();
        assert_eq!(
            editor.when.as_ref().map(|when| when.0.as_str()),
            Some("editor")
        );
    }

    #[test]
    fn release_events_are_not_special() {
        // Chords are built from the code and modifiers only, independent of the event kind.
        let mut key = ev(KeyCode::Char('q'), KeyModifiers::CONTROL);
        key.kind = KeyEventKind::Release;
        assert_eq!(Chord::from_event(&key), Chord::parse("ctrl+q").unwrap());
    }
}

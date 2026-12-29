//! The menus of the top row: File, Edit, Sessions, View, Go, Run and Help. Each opens as a menu box under
//! its word with every entry's key, as the current preset and `keymap.toml` bind it; entries that
//! do nothing in the focused pane are dimmed. ←/→ go to the next menu.

use robotou_core::{t, CommandId, MenuItem, PaneKind};

use crate::app::App;
use crate::context_menu::ContextMenu;
use crate::modes::Mode;

/// The menus: their word and the Alt+letter that opens them.
pub const MENUS: [(&str, char); 7] = [
    ("File", 'f'),
    ("Edit", 'e'),
    ("View", 'v'),
    ("Go", 'g'),
    ("Run", 'u'),
    ("Help", 'h'),
    ("Sessions", 'i'),
];

/// Visual order is independent of the numeric menu.bar bindings in user keymaps.
pub const ORDER: [usize; MENUS.len()] = [0, 1, 6, 2, 3, 4, 5];

/// Below this width the words fold into `≡`.
pub const WORDS_FROM: u16 = 90;

/// Where an entry applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applies {
    Always,
    /// An editor, or a pane with text (SQL, Settings) for the edit commands.
    Text,
    /// A code editor only.
    Editor,
}

/// `(label, command with its arguments, where it applies)` of menu `index`.
fn entries(app: &App, index: usize) -> Vec<(&'static str, &'static str, Applies)> {
    use Applies::*;
    match index {
        0 => {
            let mut list = vec![
                ("Open local folder…", "workspace.open_local_prompt", Always),
                ("Open file…", "file.open_prompt", Always),
                ("Connect to host…", "remote.open", Always),
            ];
            if app.remote.workspace.is_some() {
                list.insert(
                    1,
                    ("Open folder on {host}…", "workspace.open_prompt", Always),
                );
            }
            list.push(("Save", "editor.save", Text));
            #[cfg(any(target_os = "linux", windows))]
            if app.has_pending_drafts() {
                list.push(("Recover editor drafts…", "session.recover", Always));
                list.push(("Discard saved drafts…", "session.discard_drafts", Always));
            }
            if app.remote.connection.is_some() {
                list.push(("Ports: forward one here…", "remote.ports", Always));
            }
            if app.command_visible("drive.quark") {
                list.push(("Quark Drive", "drive.quark", Always));
            }
            if app.command_visible("remote.usb") {
                list.push(("USB mapping: inspect local devices", "remote.usb", Always));
            }
            if app.remote.workspace.is_some() {
                list.push(("Editor layout history…", "remote.layout_history", Always));
                list.push(("Save editor layout on host", "remote.layout_save", Always));
                list.push((
                    "Restore editor layout from host",
                    "remote.layout_restore",
                    Always,
                ));
                list.push(("Terminal on the host", "remote.terminal", Always));
                list.push(("Close remote workspace", "remote.close", Always));
            }
            list.push(("Settings", "app.settings", Always));
            #[cfg(any(target_os = "linux", windows))]
            if app.desk.secondary {
                list.retain(|(_, command, _)| !crate::desk::main_window_only(command));
                list.push(("Return to main window", "session.popout", Always));
                return list;
            }
            let detach = "Detach (terminals keep running)";
            #[cfg(any(target_os = "linux", windows))]
            let detach = if app.desk.display == crate::resident::Attachment::Connected {
                "Detach display (keep all sessions)"
            } else {
                detach
            };
            list.extend([(detach, "app.detach", Always), ("Quit", "app.quit", Always)]);
            list
        }
        1 => {
            vec![
                ("Undo", "editor.undo", Text),
                ("Redo", "editor.redo", Text),
                ("Cut", "editor.cut", Text),
                ("Copy", "editor.copy", Text),
                ("Paste", "editor.paste", Text),
                ("Find", "editor.find", Text),
                ("Replace", "editor.replace", Text),
                ("Find in files", "project.find", Always),
                ("Replace in files", "project.replace", Always),
                ("Duplicate line", "editor.duplicate_line", Text),
                ("Comment", "editor.toggle_comment", Editor),
                ("Add cursor at next match", "editor.cursor_next_match", Text),
                ("Remove last cursor", "editor.cursor_remove_last", Text),
                (
                    "Add cursors at all matches",
                    "editor.cursor_all_matches",
                    Text,
                ),
                ("Add cursor above", "editor.cursor_above", Text),
                ("Add cursor below", "editor.cursor_below", Text),
                ("Manage language servers", "lsp.manage", Always),
                ("Project language server downloads", "lsp.project", Always),
                ("Format", "lsp.format", Editor),
                ("Rename", "lsp.rename", Editor),
                #[cfg(feature = "desktop")]
                (
                    "Screenshot, scrolling capture and OCR",
                    "screen.capture",
                    Always,
                ),
            ]
        }
        2 => {
            let files_focused = app
                .panes
                .get(&app.focused_id())
                .is_some_and(|pane| pane.kind() == PaneKind::Files);
            let mut list = vec![
                ("Files panel", "panel.toggle_files", Always),
                ("Git panel", "panel.toggle_git", Always),
                ("Database box", "panel.toggle_db", Always),
                ("Terminal panel", "panel.toggle_terminal", Always),
                ("Agent panel", "panel.toggle_agent", Always),
                ("Sync center", "sync.center", Always),
                ("Problems", "problems.open", Always),
                ("Debug", "debug.open", Always),
                ("Hide all panels", "panel.hide_all", Always),
                ("Show hidden files", "files.toggle_hidden", Always),
                ("Preview file as text", "file.preview", Always),
                ("Preview image in terminal", "file.preview_image", Always),
                ("Preview in editor", "file.preview_window", Always),
                #[cfg(all(feature = "desktop", target_os = "linux"))]
                ("Open media stream…", "file.stream", Always),
                ("Preview in workspace", "file.preview_rich", Always),
                (
                    "Toggle preview following file selection",
                    "file.preview_follow",
                    Always,
                ),
                (
                    "Preview in web view",
                    if files_focused {
                        "files.preview_web"
                    } else {
                        "file.preview_web"
                    },
                    Always,
                ),
                ("Open file in desktop program", "file.open_outside", Always),
                ("Split right", "pane.split_right", Always),
                ("Split down", "pane.split_down", Always),
                ("Zoom", "pane.zoom", Always),
                ("Close pane", "pane.close", Always),
                ("Next workspace", "tab.next", Always),
                ("Previous workspace", "tab.prev", Always),
            ];
            if robotou_core::graphics::cell_size().is_none() {
                list.retain(|(_, command, _)| {
                    !matches!(*command, "file.preview_rich" | "file.stream")
                });
            } else {
                list.retain(|(_, command, _)| {
                    !matches!(
                        *command,
                        "file.preview_image" | "file.preview_web" | "files.preview_web"
                    )
                });
                #[cfg(feature = "desktop")]
                list.push(("Edit Markdown visually", "file.edit_markdown", Always));
                list.push(("Edit source", "file.edit_source", Always));
                #[cfg(feature = "desktop")]
                list.insert(0, ("Workspace background", "desktop.background", Always));
            }
            let at = 3.min(list.len());
            for descriptor in crate::addons::descriptors().into_iter().rev() {
                for launcher in descriptor.launchers.into_iter().rev() {
                    list.insert(at, (launcher.title, launcher.command, Always));
                }
            }
            list
        }
        3 => vec![
            ("Search everywhere", "goto.file", Always),
            ("Actions", "palette.open", Always),
            ("Symbol of the file", "palette.open @", Always),
            ("Line", "palette.open :", Editor),
            ("Definition", "lsp.goto_definition", Editor),
            ("Usages", "lsp.references", Editor),
            ("Back", "nav.back", Always),
            ("Forward", "nav.forward", Always),
            ("Next problem", "problems.next", Always),
            ("Previous problem", "problems.prev", Always),
            ("Next file", "editor.next_tab", Editor),
            ("Previous file", "editor.prev_tab", Editor),
        ],
        4 => vec![
            ("Continue", "debug.continue", Always),
            ("Stop", "debug.stop", Always),
            ("Toggle breakpoint", "debug.toggle_breakpoint", Editor),
            ("Step over", "debug.step_over", Always),
            ("Step into", "debug.step_in", Always),
            ("Step out", "debug.step_out", Always),
            ("Debug pane", "debug.open", Always),
            (
                "Run a command in the terminal…",
                "cmdline.prefill term run",
                Always,
            ),
        ],
        #[cfg(any(target_os = "linux", windows))]
        6 if app.desk.secondary => vec![
            ("Return to main window", "session.popout", Always),
            ("Session manager", "sessions.open", Always),
        ],
        6 => {
            let mut list = vec![
                ("Open", "", Always),
                ("Open local folder…", "workspace.open_local_prompt", Always),
            ];
            if app.remote.workspace.is_some() {
                list.push(("Open folder on {host}…", "workspace.open_prompt", Always));
            }
            list.extend([
                ("Connect to host…", "remote.open", Always),
                ("Recent and running…", "workspace.pick", Always),
                ("Switch", "", Always),
                ("Previous workspace", "session.prev", Always),
                ("Next workspace", "session.next", Always),
            ]);
            #[cfg(any(target_os = "linux", windows))]
            list.push((
                if app.desk.window.is_some() {
                    "Cancel opening window"
                } else {
                    "Show workspace in a separate window"
                },
                "session.popout",
                Always,
            ));
            list.extend([
                ("Saved sessions", "", Always),
                ("New named session…", "session.new_prompt", Always),
                ("Manage saved sessions…", "session.manage", Always),
                ("Activity", "", Always),
                ("Session manager", "sessions.open", Always),
                ("Jobs and alerts", "session.activity", Always),
            ]);
            #[cfg(target_os = "linux")]
            list.push(("Connection center", "session.connections", Always));
            list
        }
        _ => vec![
            ("All keys", "keys.show", Always),
            ("What to type in the palette", "palette.open ?", Always),
            ("Messages", "messages.show", Always),
            ("Pending notifications", "messages.pending", Always),
            (
                "Clear all notifications and history",
                "messages.clear",
                Always,
            ),
            ("Sponsor Robotou", "help.sponsor", Always),
            ("Check for updates…", "app.update", Always),
        ],
    }
}

/// Every text the menus show through `tr`, for the translation check.
#[cfg(test)]
pub fn chrome(app: &App) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = MENUS.iter().map(|(word, _)| *word).collect();
    for index in 0..MENUS.len() {
        out.extend(entries(app, index).into_iter().map(|(label, _, _)| label));
    }
    out.extend([
        "Ports: forward one here…",
        "Editor layout history…",
        "Save editor layout on host",
        "Restore editor layout from host",
        "Terminal on the host",
        "Close remote workspace",
        "not here: focus an editor",
    ]);
    out
}

impl App {
    pub(crate) fn pane_key_overridden(&self, key: &str) -> bool {
        use ratatui::crossterm::event::KeyEvent;
        use robotou_core::keymap::Chord;
        let Ok(chord) = Chord::parse(&key.to_ascii_lowercase()) else {
            return false;
        };
        self.keymap
            .lookup(
                &KeyEvent::new(chord.code, chord.mods),
                Some(self.focused_kind().context()),
            )
            .is_some_and(|binding| binding.overrides_pane_key())
    }

    /// The preferred key that runs `command` in the focused pane. A shortcut that opens the
    /// command's prompt or confirmation counts as the same action.
    pub(crate) fn chord_of(&self, command: &str) -> String {
        let mut words = command.split_whitespace();
        let id = words.next().unwrap_or_default();
        let args: Vec<&str> = words.collect();
        let focused = self.focused_kind();
        self.keymap
            .preferred_binding(Some(focused.context()), |binding| {
                if binding.command.as_str() == "editor.close_tab"
                    && self.focused_sub_tab_count() <= 1
                {
                    return id == "pane.close" && args.is_empty();
                }
                binding.matches_action(id, &args)
            })
            .map(|binding| {
                crate::key_prefix::label(
                    binding.chord,
                    crate::key_prefix::binding(&self.keymap, focused.context()),
                )
            })
            .unwrap_or_default()
    }

    fn applies(&self, applies: Applies) -> bool {
        match applies {
            Applies::Always => true,
            Applies::Text => matches!(
                self.focused_kind(),
                PaneKind::Editor | PaneKind::Sql | PaneKind::Settings
            ),
            Applies::Editor => self.focused_kind() == PaneKind::Editor,
        }
    }

    pub(crate) fn management_menu(&mut self) {
        let rows = [
            ("s", "Save session as…", "session.save_prompt"),
            ("r", "Rename session…", "session.rename_prompt"),
            ("d", "Delete session…", "session.delete_prompt"),
            ("p", "Prune missing workspaces", "workspace.prune"),
        ];
        self.mode = Mode::Context(ContextMenu {
            items: rows
                .iter()
                .map(|&(key, label, command)| MenuItem {
                    key: key.into(),
                    label: label.into(),
                    command: command.into(),
                })
                .collect(),
            keys: rows
                .iter()
                .map(|(_, _, command)| self.chord_of(command))
                .collect(),
            at: (1, 2),
            question: Some(robotou_core::t!("Manage sessions…")),
            ..Default::default()
        });
    }

    /// Opens menu `index` under its word.
    pub(crate) fn open_menu(&mut self, index: usize) {
        let index = index.min(MENUS.len() - 1);
        let entries = entries(self, index);
        // These commands were present in v0.10.5-linux.8. Keep their English mnemonics stable
        // when optional rows appear; new rows must use one of the remaining letters.
        let stable_letter = |command: &str| match (index, command) {
            (0, "workspace.open_local_prompt") => Some('o'),
            (0, "file.open_prompt") => Some('p'),
            (0, "remote.open") => Some('c'),
            (0, "editor.save") => Some('s'),
            (0, "app.settings") => Some('e'),
            (0, "app.detach") => Some('d'),
            (0, "app.quit") => Some('q'),
            (6, "workspace.pick") => Some('r'),
            (6, "session.prev") => Some('p'),
            (6, "session.next") => Some('n'),
            (6, "session.popout") => Some('s'),
            (6, "session.activity") => Some('w'),
            (6, "session.connections") => Some('c'),
            (6, "session.new_prompt") => Some('e'),
            (6, "session.manage") => Some('m'),
            (6, "sessions.open") => Some('i'),
            _ => None,
        };
        let reserved: String = entries
            .iter()
            .filter_map(|(_, command, _)| stable_letter(command))
            .collect();
        let mut used = String::new();
        let mut items = Vec::new();
        let mut keys = Vec::new();
        let mut dimmed = Vec::new();
        for (label, command, applies) in entries {
            let label = if label == "Open folder on {host}…" {
                t!(
                    "Open folder on {host}…",
                    host = self
                        .remote
                        .workspace
                        .as_ref()
                        .map_or("", |workspace| workspace.key.as_str())
                )
            } else {
                label.to_string()
            };
            // The entry's letter: the first of its label not taken yet.
            let shown = robotou_core::i18n::tr(&label);
            let letter = stable_letter(command)
                .map(|letter| letter.to_string())
                .or_else(|| {
                    shown
                        .chars()
                        .map(|c| c.to_lowercase().next().unwrap_or(c))
                        .find(|c| {
                            !command.is_empty()
                                && c.is_alphanumeric()
                                && c.is_ascii()
                                && !used.contains(*c)
                                && !reserved.contains(*c)
                        })
                        .map(|c| c.to_string())
                })
                .unwrap_or_default();
            used.push_str(&letter);
            items.push(MenuItem {
                key: letter,
                label,
                command: CommandId::from(command),
            });
            keys.push(self.chord_of(command));
            dimmed.push(
                command.is_empty()
                    || !self.applies(applies)
                    || (matches!(command, "session.prev" | "session.next")
                        && self.desk.tabs.len() < 2),
            );
        }
        let x = self.menu_words.get(index).copied().unwrap_or(0);
        let selected = items
            .iter()
            .position(|item| !item.command.as_str().is_empty())
            .unwrap_or(0);
        self.mode = Mode::Context(ContextMenu {
            items,
            at: (x, 1),
            selected,
            bar: Some(index),
            keys,
            dimmed,
            question: None,
            ..Default::default()
        });
    }
}

#[test]
fn advanced_features_require_independent_opt_in_and_reset_live() {
    let mut app = App::new_default();
    for (profile, quark, usb) in [
        ("", false, false),
        (
            "[[remote.hosts]]\nid='old'\nusb=['1234:abcd']",
            false,
            false,
        ),
        ("[addons.quark]\nenabled=true", true, false),
        ("[advanced]\nusb_mapping=true", false, true),
        (
            "[advanced]\nusb_mapping=true\n[addons.quark]\nenabled=true",
            true,
            true,
        ),
        ("", false, false),
    ] {
        app.execute("addons.configure", vec![profile.into()])
            .unwrap();
        let file = entries(&app, 0);
        for (id, visible) in [
            ("drive.quark", quark),
            ("remote.usb", usb),
            ("remote.usb.list", usb),
        ] {
            if id != "remote.usb.list" {
                assert_eq!(file.iter().any(|(_, command, _)| *command == id), visible);
            }
            assert_eq!(
                app.palette_items(id).iter().any(|s| s.id.as_str() == id),
                visible
            );
            if !visible {
                assert!(app.execute(id, vec![]).is_err());
                assert!(matches!(app.mode, Mode::Normal));
            }
        }
    }
}

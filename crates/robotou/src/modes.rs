//! The input layers on top of normal work: the palette ([`crate::palette`]), the pickers of
//! hosts and workspaces, the ports popup and the right-click menu, and the project file listing
//! the palette searches.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::i18n::tr;
use robotou_core::CommandSpec;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::thread;

use crate::app::App;

/// Which input layer owns the keyboard.
#[derive(Debug, Default)]
pub enum Mode {
    /// Keys go to the keymap and the focused pane.
    #[default]
    Normal,
    /// The command palette is open.
    Palette(crate::palette::PaletteState),
    /// The remote host picker is open.
    HostPicker(HostPickerState),
    /// The ports popup: the host's listening ports and the forwards.
    Ports(crate::ports::PortsState),
    Lsp(Box<crate::lsp::manage::Manager>),
    SessionLabel(Box<crate::term_sessions::labels::Editor>),
    HostSessions(Box<crate::term_sessions::import::Picker>),
    Devices(Box<crate::device_sessions::Picker>),
    Quark(Box<crate::quark::Picker>),
    Usb(crate::usb::Picker),
    /// The right-click menu is open.
    Context(crate::context_menu::ContextMenu),
    /// The workspace picker is open.
    Workspaces(crate::workspaces::PickerState),
    /// A host's password is asked for.
    Password(crate::ssh_password::PasswordState),
    /// Whether to trust a new host's key is asked.
    HostKey(crate::ssh_password::HostKeyState),
    /// The confirm box asks before a risky action.
    Confirm(crate::confirm::ConfirmState),
    /// A recursive transfer is waiting for an overwrite/skip/cancel decision.
    TransferConfirm(crate::transfer_confirm::TransferConfirmState),
    /// The list of running jobs.
    Jobs(crate::jobs::JobsState),
    SyncCenter(Box<crate::sync_hub::Center>),
    #[cfg(target_os = "linux")]
    Connections(Box<crate::connections::Center>),
    /// The upward host monitor telemetry detail card.
    Metrics(crate::host_metrics::MetricsCardState),
}

impl Mode {
    /// The name shown at the left of the hint line, so it is always clear what keys do.
    /// `WORK`: keys go to the focused pane (typing edits, the pane's shortcuts apply).
    pub fn label(&self) -> &'static str {
        match self {
            Mode::Normal => "WORK",
            Mode::Palette(_) => "PALETTE",
            Mode::HostPicker(_) => "PICK HOST",
            Mode::Ports(_) => "PORTS",
            Mode::Lsp(_) => "LSP",
            Mode::SessionLabel(_) => "Display name",
            Mode::HostSessions(_) => "Add from host",
            Mode::Devices(_) => "Telnet / Serial",
            Mode::Quark(_) => "Quark Drive",
            Mode::Usb(_) => "USB",
            Mode::Context(_) => "MENU",
            Mode::Workspaces(_) => "WORKSPACES",
            Mode::Password(_) => "PASSWORD",
            Mode::HostKey(_) => "HOST KEY",
            Mode::Confirm(_) | Mode::TransferConfirm(_) => "CONFIRM",
            #[cfg(target_os = "linux")]
            Mode::Connections(_) => "Connection center",
            Mode::SyncCenter(_) => "Sync center",
            Mode::Jobs(_) => "JOBS",
            Mode::Metrics(_) => "MONITOR",
        }
    }

    /// The keys of this mode, for the hint line: `(key, what it does)`. `WORK`'s keys depend on
    /// the keymap and the focused pane, so the app adds them; it has none here.
    pub fn keys(&self) -> Vec<(&'static str, &'static str)> {
        let list = [("↑↓", "choose"), ("type", "filter"), ("Ctrl+U", "clear")];
        let mut keys = match self {
            Mode::Normal => return Vec::new(),
            Mode::Lsp(state) => return state.keys(),
            Mode::SessionLabel(editor) => return editor.keys(),
            Mode::Context(menu) if menu.showing_more() => {
                return vec![
                    ("↑↓", "choose"),
                    ("Enter", "run"),
                    ("← / Esc", "Back to menu"),
                ];
            }
            Mode::Context(menu) if !menu.alternate.is_empty() => {
                return vec![
                    ("↑↓", "choose"),
                    ("Enter", "run"),
                    ("→", "More actions"),
                    ("Esc", "close"),
                ];
            }
            Mode::Context(_) => {
                return vec![
                    ("↑↓", "choose"),
                    ("Enter", "run"),
                    ("letter", "run an entry"),
                    ("Esc", "close"),
                ]
            }
            Mode::Palette(p) if p.review_index().is_some() => {
                let mut keys = vec![("Esc", "Back")];
                if p.marked_len() > 0 {
                    keys.extend([
                        ("↑↓", "choose"),
                        ("a", "Add to Agent draft"),
                        ("Delete", "Remove from selection"),
                        ("Enter", "Open selected"),
                    ]);
                }
                if p.can_undo_removal() {
                    keys.push(("Ctrl+Z", "Undo removal"));
                }
                return keys;
            }
            Mode::Palette(p) if p.picker.is_some() => {
                let mut keys = vec![
                    ("↑↓", "choose"),
                    ("Tab", "fill in"),
                    ("Alt+↑", "Parent folder"),
                    ("Enter", p.enter_label()),
                ];
                if p.folder_choice {
                    keys.push(("Ctrl+Enter", "Select folder"));
                }
                if p.can_review() {
                    keys.insert(0, ("F6", "Review selection"));
                }
                if p.opens_files() {
                    keys.insert(1, ("Ins", "Mark file"));
                    keys.insert(2, ("Shift+↑↓", "Mark range"));
                }
                keys.push((
                    "Esc",
                    if p.marked_len() > 0 {
                        "Clear marks"
                    } else {
                        "close"
                    },
                ));
                return keys;
            }
            Mode::Palette(_) => {
                return vec![
                    ("Enter", "run"),
                    ("↑↓", "choose"),
                    ("Tab", "fill in"),
                    ("?", "what to type"),
                    ("Esc", "close"),
                ]
            }
            Mode::Password(_) => {
                return vec![("Enter", "connect"), ("Ctrl+U", "clear"), ("Esc", "close")]
            }
            Mode::HostKey(_) => {
                return vec![("yes + Enter", "trust and connect"), ("Esc", "close")]
            }
            #[cfg(target_os = "linux")]
            Mode::Connections(center) => return center.keys(),
            Mode::SyncCenter(_) => {
                return vec![
                    ("↑↓", "choose"),
                    ("Enter", "open"),
                    ("F5", "sync"),
                    ("s", "settings"),
                    ("h", "Sync history"),
                    ("Esc", "close"),
                ]
            }
            Mode::Jobs(_) => return vec![("↑↓", "choose"), ("x", "stop it"), ("Esc", "close")],
            Mode::Metrics(_) => {
                return vec![
                    ("←→", "choose"),
                    ("Enter", "run"),
                    ("F5", "refresh"),
                    ("s", "settings"),
                    ("Esc", "close"),
                ]
            }
            Mode::Confirm(state)
                if matches!(state.then, crate::confirm::Then::ProjectDownloads(_)) =>
            {
                return vec![
                    ("←→", "choose"),
                    ("Enter", "press the chosen button"),
                    ("Esc", "Later"),
                ]
            }
            Mode::Confirm(state) if matches!(state.then, crate::confirm::Then::LspPackage(_)) => {
                return vec![
                    ("←→", "choose"),
                    ("Enter", "press the chosen button"),
                    ("Esc", "cancel"),
                ]
            }
            Mode::Confirm(state) if matches!(state.then, crate::confirm::Then::AgentFiles(_)) => {
                return vec![
                    ("s", "Saved copy"),
                    ("e", "Editor snapshot"),
                    ("Tab", "choose"),
                    ("Enter", "press the chosen button"),
                    ("Esc", "cancel"),
                ];
            }
            Mode::Confirm(state) if matches!(state.then, crate::confirm::Then::Quit) => {
                return vec![
                    ("k", "Keep running"),
                    ("y", "Close terminals"),
                    ("←→", "choose"),
                    ("Enter", "press the chosen button"),
                    ("Esc", "cancel"),
                ]
            }
            Mode::Confirm(_) => {
                return vec![
                    ("y", "go ahead"),
                    ("n", "cancel"),
                    ("←→", "choose"),
                    ("Enter", "press the chosen button"),
                    ("Esc", "cancel"),
                ]
            }
            Mode::TransferConfirm(_) => {
                return vec![
                    ("Tab", "choose"),
                    ("Space", "toggle / press"),
                    ("Enter", "press the chosen button"),
                    ("Esc", "cancel transfer"),
                ]
            }
            Mode::HostPicker(st) if st.open_workspace => vec![("Enter", "choose its folder")],
            Mode::HostPicker(_) => vec![("Enter", "connect")],
            Mode::Ports(st) if st.choosing.is_some() => {
                return vec![
                    ("Enter", "forward"),
                    ("↑↓", "choose"),
                    ("type", "a port"),
                    ("Esc", "back to the list"),
                ]
            }
            Mode::Ports(_) => vec![("Enter", "forward / stop"), ("type", "8080:3000")],
            Mode::HostSessions(_) => vec![("Enter", "Add from host"), ("F5", "refresh")],
            Mode::Devices(state) => return state.keys(),
            Mode::Quark(state) => return state.keys(),
            Mode::Usb(state) if state.sharing_active() => {
                return vec![("Enter", "Stop sharing"), ("Esc", "close")]
            }
            Mode::Usb(state) if state.confirming_share() => {
                return vec![("↑↓", "choose"), ("Enter", "confirm"), ("Esc", "cancel")]
            }
            Mode::Usb(state) if state.details => {
                return vec![
                    ("Enter", "choose"),
                    ("F5", "refresh"),
                    ("Esc", "back to the list"),
                ]
            }
            Mode::Usb(state) => {
                let mut hints = vec![("Enter", "Details"), ("F5", "refresh")];
                hints.extend(list);
                hints.push((
                    "Esc",
                    if state.query.is_empty() {
                        "close"
                    } else {
                        "clear"
                    },
                ));
                return hints;
            }
            Mode::Workspaces(_) => {
                vec![("Enter", "open"), ("F2", "rename"), ("Del", "remove")]
            }
        };
        keys.extend(list);
        keys.push(("Esc", "close"));
        keys
    }
}

/// One host the picker offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostChoice {
    /// What the picker shows.
    pub label: String,
    /// What is passed to `ssh`.
    pub destination: String,
    /// The profile's id when the host comes from a profile.
    pub profile: Option<String>,
}

/// State of the host picker popup.
#[derive(Debug, Default)]
pub struct HostPickerState {
    /// What has been typed to filter the hosts.
    pub query: String,
    /// Highlighted row among the matches.
    pub selected: usize,
    pub hosts: Vec<HostChoice>,
    /// Whether choosing a host opens it as the workspace (`remote open`) or only connects.
    pub open_workspace: bool,
}

impl HostPickerState {
    pub fn new(hosts: Vec<HostChoice>) -> HostPickerState {
        HostPickerState {
            hosts,
            ..HostPickerState::default()
        }
    }

    /// Indexes into `hosts` whose label contains the query, starts first as in form suggestions.
    pub fn matches(&self) -> Vec<usize> {
        let query = self.query.trim().to_lowercase();
        let mut matches: Vec<usize> = (0..self.hosts.len())
            .filter(|&i| {
                let host = &self.hosts[i];
                host.label.to_lowercase().contains(&query)
                    || host.destination.to_lowercase().contains(&query)
                    || host
                        .profile
                        .as_deref()
                        .is_some_and(|profile| profile.to_lowercase().contains(&query))
            })
            .collect();
        matches.sort_by_key(|&i| {
            let host = &self.hosts[i];
            let starts = host.label.to_lowercase().starts_with(&query)
                || host.destination.to_lowercase().starts_with(&query)
                || host
                    .profile
                    .as_deref()
                    .is_some_and(|profile| profile.to_lowercase().starts_with(&query));
            (!starts, i)
        });
        matches.truncate(robotou_core::suggest::CANDIDATE_LIMIT);
        matches
    }

    /// The rows shown: the hosts that match, then what was typed as a destination of its own
    /// (`user@host`), unless a listed host is exactly that.
    pub fn rows(&self) -> Vec<HostChoice> {
        let mut rows: Vec<HostChoice> = self
            .matches()
            .into_iter()
            .map(|i| self.hosts[i].clone())
            .collect();
        let typed = self.query.trim();
        let listed = self
            .hosts
            .iter()
            .any(|h| h.destination == typed || h.profile.as_deref() == Some(typed));
        if !typed.is_empty() && !typed.contains(char::is_whitespace) && !listed {
            rows.push(HostChoice {
                label: format!("⇄ {typed}  ({})", tr("as typed")),
                destination: typed.to_string(),
                profile: None,
            });
        }
        rows
    }
}

/// The project files the palette searches, listed on a worker thread when it opens.
#[derive(Debug, Default)]
pub struct FileListing {
    /// Project files, relative to the files root.
    pub files: Vec<PathBuf>,
    /// The listing still on its way from a worker thread. Dropped with the palette, so a
    /// closed palette's listing never reaches a later one.
    pending: Option<Receiver<Vec<PathBuf>>>,
}

impl FileListing {
    /// A listing made by `list` on a worker thread; the files appear after
    /// [`FileListing::poll`]. Typing works while they load.
    pub fn loading(list: impl FnOnce() -> Vec<PathBuf> + Send + 'static) -> Self {
        let (tx, rx) = channel();
        thread::spawn(move || {
            // The palette may be gone by now; then nobody wants the listing.
            let _ = tx.send(list());
        });
        FileListing {
            pending: Some(rx),
            ..FileListing::default()
        }
    }

    /// True while the file listing has not arrived.
    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    /// Takes the listing if it has arrived. Returns true when it did.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(files) => {
                self.files = files;
                self.pending = None;
                true
            }
            Err(TryRecvError::Empty) => false,
            // The worker died without an answer: show what there is rather than "loading".
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                true
            }
        }
    }
}

/// Fuzzy-matches `query` against the file paths. An empty query keeps every file in order.
pub fn goto_matches(files: &[PathBuf], query: &str) -> Vec<usize> {
    let query = query.trim();
    if query.is_empty() {
        return (0..files.len()).collect();
    }
    let mut matcher = Matcher::new(Config::DEFAULT);
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored: Vec<(u32, usize)> = files
        .iter()
        .enumerate()
        .filter_map(|(i, file)| {
            let text = file.to_string_lossy();
            let hay = Utf32Str::new(&text, &mut buf);
            pattern.score(hay, &mut matcher).map(|s| (s, i))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, i)| i).collect()
}

fn has_ctrl_or_alt(key: &KeyEvent) -> bool {
    key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

impl App {
    /// The ids of the commands of the panes in the active tab, which the palette offers before
    /// the others.
    fn tab_commands(&self) -> std::collections::HashSet<String> {
        // An open box: its pane's.
        let ids = match self.modal_pane() {
            Some(id) => vec![id],
            None => self.ws.active_tab().layout.pane_ids(),
        };
        ids.into_iter()
            .filter_map(|id| self.panes.get(&id))
            .flat_map(|pane| pane.commands())
            .map(|spec| spec.id.0)
            .collect()
    }

    pub(crate) fn command_visible(&self, id: &str) -> bool {
        if matches!(
            id,
            "remote.layout_save" | "remote.layout_restore" | "remote.layout_history"
        ) {
            return self.remote.workspace.is_some();
        }
        if id == "agent.add_diff" {
            return self.active_diff_editor().is_some();
        }
        if id == "sync.calendar_setup" {
            return matches!(
                self.modal,
                Some(crate::app::Launcher::Addon("calendar" | "mail"))
            );
        }
        if !crate::addons::command_visible(id) {
            return false;
        }
        if let Some((addon, command)) = crate::addons::command(id) {
            use robotou_addon_api::CommandTarget::*;
            return match command.target {
                Launcher { .. } | Overlay => true,
                NoticeAndClose { .. } => false,
                _ => self.focused_kind().scope() == Some(addon.as_str()),
            };
        }
        true
    }

    /// Exact names win over fuzzy matches, then prefer actions in the active tab or box.
    pub fn palette_items(&self, query: &str) -> Vec<CommandSpec> {
        let tab = self.tab_commands();
        let mut matches = self.registry.fuzzy(query);
        let q = query.trim();
        matches.retain(|spec| {
            self.command_visible(spec.id.as_str())
                && (spec.id.as_str() != "ssh.route" || matches!(q, "ssh route" | "ssh.route"))
        });
        matches.sort_by_cached_key(|spec| {
            let exact = spec.id.as_str().eq_ignore_ascii_case(q)
                || spec.title.eq_ignore_ascii_case(q)
                || tr(&spec.title).eq_ignore_ascii_case(q);
            (!exact, !tab.contains(&spec.id.0))
        });
        matches.into_iter().cloned().collect()
    }

    /// Keys of the host picker: type to filter, arrows to move, Enter connects, Esc closes.
    pub fn handle_host_picker_key(&mut self, key: KeyEvent) {
        let key = robotou_core::suggest::form_key(key);
        let mut st = match std::mem::take(&mut self.mode) {
            Mode::HostPicker(state) => state,
            other => {
                self.mode = other;
                return;
            }
        };
        let count = st.rows().len();
        match key.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                if let Some(host) = st.rows().get(st.selected).cloned() {
                    self.pick_host(&host, st.open_workspace);
                }
                return;
            }
            KeyCode::Tab => {
                if let Some(host) = st.rows().get(st.selected).cloned() {
                    st.query = host.profile.unwrap_or(host.destination);
                    st.selected = 0;
                }
            }
            KeyCode::Up => st.selected = st.selected.saturating_sub(1),
            KeyCode::Down => st.selected = (st.selected + 1).min(count.saturating_sub(1)),
            KeyCode::Backspace => {
                st.query.pop();
                st.selected = 0;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                st.query.clear();
                st.selected = 0;
            }
            KeyCode::Char(c) if !has_ctrl_or_alt(&key) => {
                st.query.push(c);
                st.selected = 0;
            }
            _ => {}
        }
        self.overlay_scrollbar_content.changed();
        self.mode = Mode::HostPicker(st);
    }
}

impl App {
    /// Keys in the workspace picker: like the host picker, and Delete removes a row.
    pub fn handle_workspace_picker_key(&mut self, key: KeyEvent) {
        let mut st = match std::mem::take(&mut self.mode) {
            Mode::Workspaces(state) => state,
            other => {
                self.mode = other;
                return;
            }
        };
        let matches = st.matches();
        let count = matches.len();
        match key.code {
            KeyCode::Esc if st.deleting_sessions => return self.management_menu(),
            KeyCode::Esc => return,
            KeyCode::Enter if !st.deleting_sessions => {
                if let Some(choice) = matches.get(st.selected).map(|&i| st.choices[i].clone()) {
                    self.pick_workspace(choice);
                }
                return;
            }
            KeyCode::Delete | KeyCode::Enter => {
                if let Some(&index) = matches.get(st.selected) {
                    self.delete_workspace_choice(&mut st, index);
                    if !matches!(self.mode, Mode::Normal) {
                        return;
                    }
                }
            }
            KeyCode::F(2) if !st.deleting_sessions => {
                if let Some(choice) = matches.get(st.selected).map(|&i| st.choices[i].clone()) {
                    self.rename_workspace_choice(&choice);
                    if !matches!(self.mode, Mode::Normal) {
                        return;
                    }
                }
            }
            KeyCode::Up => st.selected = st.selected.saturating_sub(1),
            KeyCode::Down => st.selected = (st.selected + 1).min(count.saturating_sub(1)),
            KeyCode::Backspace => {
                st.query.pop();
                st.selected = 0;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                st.query.clear();
                st.selected = 0;
            }
            KeyCode::Char(c) if !has_ctrl_or_alt(&key) => {
                st.query.push(c);
                st.selected = 0;
            }
            _ => {}
        }
        self.overlay_scrollbar_content.changed();
        self.mode = Mode::Workspaces(st);
    }
}

impl App {
    /// Completions of `remote open <host> <folder>` after `head`: the host, from the profiles
    /// and SSH aliases, then the folder there, listed over SFTP as it is typed. `spaced`: the
    /// line ends in a space, so the host is typed in full.
    pub(crate) fn remote_open_completions(
        &mut self,
        hosts: &[HostChoice],
        head: &str,
        rest: &str,
        spaced: bool,
    ) -> (Vec<(String, String, bool)>, bool) {
        let split = match rest.split_once(char::is_whitespace) {
            None if spaced => Some((rest, "")),
            other => other,
        };
        let Some((target, typed)) = split else {
            let user = rest.rsplit_once('@').map(|(user, _)| format!("{user}@"));
            let mut names: Vec<String> = hosts
                .iter()
                .filter_map(|host| {
                    user.as_deref().map_or_else(
                        || Some(host.profile.as_ref().unwrap_or(&host.destination).clone()),
                        |user| {
                            robotou_core::ssh_hosts::format_host_destination(
                                &host.destination,
                                user,
                            )
                        },
                    )
                })
                .filter(|name| name.starts_with(rest) && name != rest)
                .collect();
            names.dedup();
            return (
                names
                    .into_iter()
                    .take(crate::palette::MAX_ROWS)
                    .map(|name| (format!("{head}{name} "), name, false))
                    .collect(),
                false,
            );
        };
        let typed = typed.trim_start();
        let destination = self
            .remote
            .hosts
            .iter()
            .find(|h| h.id == target)
            .map_or_else(|| target.to_string(), |h| h.destination.clone());
        if robotou_remote::ssh::check_destination(&destination).is_err() {
            return (Vec::new(), false);
        }
        if self
            .palette_remote_dirs
            .as_ref()
            .is_none_or(|d| d.destination() != destination)
        {
            let lister = (self.remote.open_dir_lister)(&self.remote.ssh, &destination);
            self.palette_remote_dirs =
                Some(crate::remote_dirs::RemoteDirs::start(&destination, lister));
        }
        let dirs = self.palette_remote_dirs.as_mut().expect("just set");
        let (folders, whole) =
            crate::remote_dirs::complete(dirs, typed, crate::palette::MAX_ROWS).unwrap_or_default();
        (
            folders
                .into_iter()
                .map(|folder| {
                    let quoted = robotou_core::cmdline::quote_arg(&folder);
                    (format!("{head}{target} {quoted}"), folder, true)
                })
                .collect(),
            whole,
        )
    }
}

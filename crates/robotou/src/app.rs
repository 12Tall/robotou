//! Application state: tabs, panes, focus, modes and command dispatch.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout as RLayout, Rect};
use robotou_core::keymap::Keymap;
use robotou_core::layout::split_rect;
use robotou_core::t;
use robotou_core::{
    neighbor_in, CommandRegistry, CommandSpec, Ctx, Diagnostic, Direction, DividerId, Handled,
    HitMap, Layout, LspPos, Pane, PaneEvent, PaneId, PaneKind, Request, Scrollbar, ScrollbarRegion,
    SplitDir, Tab, Workspace, WorkspaceFileOperation,
};
use robotou_lsp::LspManager;
use serde_json::Value;

use crate::agent_tools::AgentJob;
use crate::lsp::Place;
use crate::modes::{FileListing, Mode};
use crate::mouse::Drag;
use crate::panes::make_pane;
use crate::ui;

/// How long a status message stays visible.
pub const STATUS_TTL: Duration = Duration::from_secs(4);
/// How often the session is saved while something changed.
pub const AUTOSAVE_EVERY: Duration = Duration::from_secs(30);
/// Most entries the go-to-file popup lists from a project walk.
pub const PROJECT_FILE_CAP: usize = 20_000;
/// Share of a centre split moved by one resize key press.
const RESIZE_STEP: f32 = 0.05;
/// Cells moved by one resize key press on a dock.
const DOCK_STEP: i32 = 2;

#[cfg(all(test, feature = "mail"))]
thread_local! {
    static ADDON_VALIDATOR_INVOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, feature = "mail"))]
pub(crate) fn reset_addon_validator_invocations() {
    ADDON_VALIDATOR_INVOCATIONS.with(|count| count.set(0));
}

#[cfg(all(test, feature = "mail"))]
pub(crate) fn addon_validator_invocations() -> usize {
    ADDON_VALIDATOR_INVOCATIONS.with(std::cell::Cell::get)
}

/// The docked panels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockKind {
    /// Project tree, left column, top.
    Files,
    /// Git panel, left column, under files.
    Git,
    /// Terminal, bottom of the centre column.
    Terminal,
    /// Agent, right column.
    Agent,
}

impl DockKind {
    /// All docks in the order the tab bar lists them.
    pub const ALL: [DockKind; 4] = [
        DockKind::Files,
        DockKind::Git,
        DockKind::Terminal,
        DockKind::Agent,
    ];

    /// Short label used in the tab bar.
    pub fn label(self) -> &'static str {
        match self {
            DockKind::Files => "files",
            DockKind::Git => "git",
            DockKind::Terminal => "term",
            DockKind::Agent => "agent",
        }
    }

    /// The pane kind of this dock.
    pub fn pane_kind(self) -> PaneKind {
        match self {
            DockKind::Files => PaneKind::Files,
            DockKind::Git => PaneKind::Git,
            DockKind::Terminal => PaneKind::Terminal,
            DockKind::Agent => PaneKind::Agent,
        }
    }

    /// Whether this dock is shown on `tab`.
    pub fn visible(self, tab: &Tab) -> bool {
        match self {
            DockKind::Files => tab.docks.files,
            DockKind::Git => tab.docks.git,
            DockKind::Terminal => tab.docks.terminal,
            DockKind::Agent => tab.docks.agent,
        }
    }

    pub(crate) fn set_visible(self, tab: &mut Tab, on: bool) {
        match self {
            DockKind::Files => tab.docks.files = on,
            DockKind::Git => tab.docks.git = on,
            DockKind::Terminal => tab.docks.terminal = on,
            DockKind::Agent => tab.docks.agent = on,
        }
    }
}

/// Where keyboard focus is: the active tab's centre pane, or a dock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// The focused pane of the active tab's centre layout.
    Center,
    /// A docked panel.
    Dock(DockKind),
    /// The open box of a launcher ([`App::modal`]).
    Modal,
}

/// A launcher's box: its panes in a layout of their own, and the one with the focus.
#[derive(Debug, Clone, PartialEq)]
pub struct BoxArea {
    pub layout: Layout,
    pub focus: PaneId,
}

impl BoxArea {
    const MAIL_PANEL_RATIO: f32 = 0.19;

    /// Upgrade only the original two-pane Mail layout. Leave custom splits alone.
    pub(crate) fn update_mail_width(&mut self, panel: PaneId, main: PaneId) {
        if let Layout::Split {
            dir: SplitDir::Right,
            ratio,
            a,
            b,
        } = &mut self.layout
        {
            if (*ratio == 0.25 || *ratio == 0.3)
                && **a == Layout::leaf(panel)
                && **b == Layout::leaf(main)
            {
                *ratio = Self::MAIL_PANEL_RATIO;
            }
        }
    }

    /// A box of one pane.
    pub fn leaf(id: PaneId) -> BoxArea {
        BoxArea {
            layout: Layout::leaf(id),
            focus: id,
        }
    }

    /// A box with a panel on the left and the other panes as tabs on the right: the DB box's
    /// db panel and consoles, the Mail box's mail panel and its folder, message or draft.
    pub fn beside(panel: PaneId, consoles: &[PaneId], focus: PaneId) -> BoxArea {
        let mut layout = Layout::leaf(panel);
        if let Some((first, rest)) = consoles.split_first() {
            layout.split(panel, SplitDir::Right, *first);
            layout.set_ratio_at(&[], 0.3);
            for id in rest {
                layout.stack_onto(*first, *id);
            }
        }
        let focus = if layout.contains(focus) {
            focus
        } else {
            consoles.first().copied().unwrap_or(panel)
        };
        layout.show(focus);
        BoxArea { layout, focus }
    }

    /// Inserts a pane beside one complete visible leaf (including all of its stacked tabs).
    /// A standalone visible panel keeps the traditional panel/content split; otherwise the
    /// focused visible leaf, or the first visible leaf, is split.
    fn insert_beside(&mut self, panel: PaneId, new: PaneId, ratio: f32) -> bool {
        let visible: Vec<PaneId> = self
            .layout
            .rects(Rect::new(0, 0, 200, 100))
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let panel_is_only_leaf = matches!(
            &self.layout,
            Layout::Leaf { pane, stack } if *pane == panel && stack.is_empty()
        );
        let target = if visible.contains(&panel) && self.layout.stack_of(panel).len() == 1 {
            Some(panel)
        } else if visible.contains(&self.focus) {
            Some(self.focus)
        } else {
            visible.first().copied()
        };
        let placed = target.is_some_and(|target| self.layout.split(target, SplitDir::Right, new));
        if placed && panel_is_only_leaf {
            self.layout.set_ratio_at(&[], ratio);
        }
        placed
    }

    /// The panes of the box, the panel first.
    pub fn pane_ids(&self) -> Vec<PaneId> {
        self.layout.pane_ids()
    }
}

/// The tools the top row launches. Each opens in a large box over the screen, which keeps its
/// pane while closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Launcher {
    Db,
    Addon(&'static str),
    Settings,
    /// The git history box; opened from the git panel or `git history`, not from the top row.
    History,
    Sessions,
    Messages,
    Support,
}

impl Launcher {
    #[allow(non_upper_case_globals)]
    pub const Mail: Launcher = Launcher::Addon("mail");
    #[allow(non_upper_case_globals)]
    pub const Otp: Launcher = Launcher::Addon("otp");

    /// In the order of the top row.
    pub const ALL: [Launcher; 4] = [
        Launcher::Db,
        Launcher::Mail,
        Launcher::Otp,
        Launcher::Settings,
    ];

    /// The short name: the hit target, and `launcher.toggle`'s argument.
    pub fn label(self) -> &'static str {
        match self {
            Launcher::Db => "db",
            Launcher::Addon(alias) => alias,
            Launcher::Settings => "settings",
            Launcher::History => "history",
            Launcher::Sessions => "sessions",
            Launcher::Messages => "messages",
            Launcher::Support => "support",
        }
    }

    /// The symbol shown before the word, and alone when the row is narrow.
    pub fn symbol(self) -> &'static str {
        match self {
            Launcher::Db => "⛁",
            Launcher::Addon(alias) => {
                crate::addons::launcher_chrome(alias).map_or("◇", |(icon, _)| icon)
            }
            Launcher::Settings => "⚙",
            Launcher::History => "⎇",
            Launcher::Sessions => "≡",
            Launcher::Messages => "✉",
            Launcher::Support => "♥",
        }
    }

    /// The word shown after the symbol.
    pub fn word(self) -> &'static str {
        match self {
            Launcher::Db => "DB",
            Launcher::Addon(alias) => {
                crate::addons::launcher_chrome(alias).map_or(alias, |(_, title)| title)
            }
            Launcher::Settings => "Settings",
            Launcher::History => "Git history",
            Launcher::Sessions => "Session manager",
            Launcher::Messages => "Notifications",
            Launcher::Support => "Sponsor Robotou",
        }
    }

    /// The panes of its box that can be closed, as tabs: the DB box's consoles and the Mail
    /// box's folder, message or draft.
    pub fn closes(self, kind: &PaneKind) -> bool {
        match self {
            Launcher::Db => *kind == PaneKind::Sql,
            Launcher::Addon(alias) => {
                crate::addons::launcher_for_alias(alias).is_some_and(|(addon, launcher)| {
                    launcher.layout.main != launcher.layout.panel
                        && crate::addons::canonical_kind(kind.clone())
                            == PaneKind::Addon {
                                addon,
                                view: launcher.layout.main,
                            }
                })
            }
            _ => false,
        }
    }

    pub fn from_label(label: &str) -> Option<Launcher> {
        Launcher::ALL
            .into_iter()
            .chain([Launcher::Sessions])
            .find(|launcher| launcher.label() == label)
            .or_else(|| {
                crate::addons::descriptors()
                    .into_iter()
                    .find_map(|descriptor| {
                        descriptor.launchers.into_iter().find_map(|launcher| {
                            launcher
                                .aliases
                                .into_iter()
                                .find(|alias| *alias == label)
                                .map(Launcher::Addon)
                        })
                    })
            })
    }
}

/// The single instances of the docked panes, shared by every tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DockPanes {
    /// Files pane.
    pub files: PaneId,
    /// Git pane.
    pub git: PaneId,
    /// The db panel: databases and tables, in the DB box.
    pub db: PaneId,
    /// The mail panel: accounts and folders, in the Mail box.
    pub mail: PaneId,
    /// Terminal pane.
    pub terminal: PaneId,
    /// Agent pane.
    pub agent: PaneId,
}

impl DockPanes {
    /// The pane id of a dock.
    pub fn get(&self, kind: DockKind) -> PaneId {
        match kind {
            DockKind::Files => self.files,
            DockKind::Git => self.git,
            DockKind::Terminal => self.terminal,
            DockKind::Agent => self.agent,
        }
    }

    /// The dock a pane id belongs to, if it is a dock.
    pub fn kind_of(&self, id: PaneId) -> Option<DockKind> {
        DockKind::ALL.into_iter().find(|k| self.get(*k) == id)
    }
}

/// Everything the running program holds.
pub struct App {
    pub(crate) desk: crate::desk::State,
    /// Tabs, their layouts and dock visibility, and dock sizes.
    pub ws: Workspace,
    /// Every live pane: centre panes and the four docks.
    pub panes: HashMap<PaneId, Box<dyn Pane>>,
    /// The dock panes.
    pub docks: DockPanes,
    /// Current focus.
    pub focus: Focus,
    /// Whether the application itself currently has terminal focus.
    application_focused: bool,
    /// The box open over the screen, if any; its pane has the focus.
    pub modal: Option<Launcher>,
    pub(crate) addon_offset: usize,
    /// Each launcher's box, kept while it is closed.
    pub boxes: HashMap<Launcher, BoxArea>,
    /// Boxes with unknown names, retained only for session round-tripping.
    pub(crate) unresolved_boxes: Vec<robotou_core::session::BoxRecord>,
    /// Original recognized box records, retaining opaque future fields while their live layout
    /// and focus continue to change.
    pub(crate) preserved_box_records: HashMap<Launcher, robotou_core::session::BoxRecord>,
    /// Opaque pane records belonging to unresolved boxes/add-ons.
    pub(crate) preserved_session_records: HashMap<PaneId, robotou_core::session::PaneRecord>,
    /// Where the focus goes back to when the box closes.
    modal_return: Focus,
    /// Known commands.
    pub registry: CommandRegistry,
    /// Plugins: found, enabled and running ones (M9).
    pub(crate) plugins: crate::plugins::Plugins,
    /// Key bindings.
    pub keymap: Keymap,
    pub(crate) prefix: crate::key_prefix::Prefix,
    /// Normal input, the shortcut menu, the command line or the palette.
    pub mode: Mode,
    /// Transient message and when it was set.
    pub status: Option<(String, Instant)>,
    pub(crate) notices: crate::notices::Notices,
    /// Set by `app.quit`; the main loop stops.
    pub quit: bool,
    /// Set by `app.detach`: the terminals were left running.
    pub detached: bool,
    /// Name of the session that is saved and autosaved.
    pub session_name: String,
    /// OS-backed ownership of the current session while persistence is enabled.
    pub(crate) session_lock: Option<crate::workspaces::SessionLock>,
    /// The host folder (key, root) this session reopens; `None` for a local one.
    pub session_place: Option<(String, String)>,
    /// A saved remote reopen kept until its workspace opens or is explicitly left.
    pub(crate) session_reopen: Option<robotou_core::session::RemoteReopen>,
    /// The local session left when a host folder opened, to go back to when it closes.
    pub session_before_host: Option<String>,
    /// Ownership of that parked local session.
    pub(crate) session_before_host_lock: Option<crate::workspaces::SessionLock>,
    /// Size of the whole screen as of the last render or resize.
    pub screen: Rect,
    /// When true, the focused centre pane fills the body.
    pub zoomed: bool,
    /// What was run and opened from the palette, newest first; read when first needed.
    pub palette_recent: Option<Vec<crate::palette::Recent>>,
    /// Something changed since the last save.
    pub changed: bool,
    /// Whether sessions are read and written at all (off in tests).
    pub persist: bool,
    /// Set when the app leaves this workspace for another: the main loop starts it.
    pub switch_to: Option<crate::workspaces::Switch>,
    /// The start-up update check, while it runs: its message, if any, goes on the status line.
    pub update_check: Option<std::sync::mpsc::Receiver<(String, bool)>>,
    /// Help › Check for updates, the install it starts, and what is new after an update.
    pub updates: crate::update_box::Updates,
    /// The diff of `changes` (Alt+D), on its way from a worker.
    pub changes_job: Option<crate::changes::ChangesJob>,
    /// When the session was last saved.
    pub last_save: Instant,
    /// The editor pane that had focus most recently; `open` and commands go there.
    pub last_editor: Option<PaneId>,
    /// The SQL console that had focus last: where `sql …` commands go from elsewhere.
    pub last_sql: Option<PaneId>,
    /// A console whose draft is not empty, after a first close: the next close discards it.
    /// The first quit with unsaved files was shown; a second one quits.
    pub quit_armed: bool,
    /// Long jobs running, oldest first (see [`crate::jobs`]).
    pub(crate) jobs: Vec<robotou_core::jobs::JobWatch>,
    /// The app-owned recursive file transfer, if any.
    pub(crate) transfers: crate::transfer::app::TransferCoordinator,
    #[cfg(target_os = "linux")]
    pub(crate) usb_share: Option<crate::usb::share::Mapping>,
    pub(crate) quark_workspace: crate::quark::workspace::WorkspaceDrive,
    pub(crate) quark_mount: Option<crate::quark::mount::Mount>,
    /// Synchronizes editor dirty transitions with every local publication.
    pub(crate) local_publication_gate: crate::publication_gate::PublicationGate,
    /// The spinner's frame last drawn.
    pub(crate) jobs_frame: u128,
    /// Choosing another workspace with unsaved files was shown; choosing one again switches.
    pub(crate) workspace_switch_armed: bool,
    /// A key, click or direct command is being handled, so nested commands share its confirmation.
    handling_input: bool,
    /// The project files the palette searches, listed the first time they are needed and
    /// dropped when it closes.
    pub palette_files: Option<FileListing>,
    /// A host's folders for completing `remote open <host> <folder>`, listed as they are
    /// typed and dropped when the palette closes.
    pub palette_remote_dirs: Option<crate::remote_dirs::RemoteDirs>,
    /// The file `@` in the palette asked its language server about, and its symbols once they
    /// came; dropped when the palette closes.
    pub palette_symbols: Option<(PathBuf, Option<Vec<robotou_core::SymbolC>>)>,
    /// The panels `panel.hide_all` hid, to bring back.
    pub hidden_docks: Vec<DockKind>,
    /// The git branch for the status row, asked for in the background.
    pub git_badge: crate::statusbar::GitPoll,
    reminders: crate::calendar::Reminders,
    pub(crate) sync_view: crate::sync_hub::Display,
    /// Target-host telemetry for Row 2 of the status bar, polled in the background.
    pub metrics: crate::host_metrics::MetricsPoll,
    /// The column each menu word of the top row starts at, for opening its menu there.
    pub menu_words: Vec<u16>,
    /// What the hint row learned, and `[ui] hints`.
    pub hint_learning: crate::hintbar::Learning,
    /// Where each status-row item was drawn, for clicks.
    pub status_targets: Vec<(Rect, crate::statusbar::StatusItem)>,
    /// Rectangles of the last render, for mouse hit testing.
    pub hitmap: HitMap,
    /// The clickable hints of the hint line, as last drawn.
    pub hint_targets: Vec<(Rect, crate::hintbar::HintAction)>,
    /// The palette's box and where its rows were drawn (row index), for clicks.
    pub palette_targets: (Rect, Vec<(Rect, usize)>),
    /// The palette list's bar, when it overflows.
    pub palette_scrollbar: Option<Scrollbar>,
    /// A palette thumb drag.
    pub palette_scrollbar_drag: Option<robotou_core::scrollbar::ScrollDrag>,
    /// The workspace, host or ports picker's bar.
    pub overlay_scrollbar: Option<Scrollbar>,
    /// A picker thumb drag.
    pub overlay_scrollbar_drag: Option<robotou_core::scrollbar::ScrollDrag>,
    pub overlay_scrollbar_content: robotou_core::scrollbar::ScrollContent,
    /// A divider is being dragged.
    pub drag: Option<Drag>,
    /// The bars drawn in the last frame, by pane and scrolling part.
    pub scrollbars_drawn: Vec<(PaneId, ScrollbarRegion)>,
    /// A scrollbar thumb being dragged.
    pub scrollbar_drag: Option<(PaneId, robotou_core::scrollbar::ScrollDrag)>,
    #[cfg(feature = "desktop")]
    capture: crate::capture::Capture,
    #[cfg(feature = "desktop")]
    pub(crate) background_requested: bool,
    /// Raw pointer height for the duration of a desktop scrollbar press.
    #[cfg(feature = "desktop")]
    pub scrollbar_press: Option<(usize, u16)>,
    /// `[ui] scrollbars`.
    pub scrollbars: bool,
    /// A tab being dragged (a top-row tab or a stack's tab), and the tab it last changed
    /// places with: the pointer has to leave that one before they swap again.
    /// The pointer and the tooltip shown there.
    pub hover: Option<crate::tooltip::Hover>,
    /// `[ui] tooltips`.
    pub tooltips: bool,
    pub(crate) launcher_order: Vec<String>,
    /// Something changed that the event loop would not redraw for (a tooltip went).
    pub redraw: bool,
    pub moving: Option<(robotou_core::hitmap::Hit, Option<robotou_core::hitmap::Hit>)>,
    /// The pane that received the last left press, which keeps getting its drags.
    pub press_target: Option<PaneId>,
    /// Cell and time of the last left press, for double clicks.
    /// The last press: where, when, and how many presses in a row it made (1 or 2).
    pub last_click: Option<(u16, u16, Instant, u8)>,
    /// How many presses in a row the press being handled makes: 1, 2 or 3.
    pub clicks: u8,
    /// The language servers of this session.
    pub lsp: LspManager,
    pub(crate) recommendations: crate::lsp::recommend::Recommendations,
    /// Missing-server questions waiting for the notification-area menu.
    pub(crate) lsp_install_questions: std::collections::VecDeque<(String, String)>,
    /// The debug session and the breakpoints.
    pub debug: crate::debug::DebugState,
    /// The Sessions tab's listing.
    pub sessions: crate::term_sessions::SessionsState,
    /// Diagnostics of every file, as the servers last published them.
    pub problems: BTreeMap<PathBuf, Vec<Diagnostic>>,
    /// Places to go back to with Ctrl+Alt+Left, most recent last.
    pub jumps_back: Vec<Place>,
    /// The editor that asked the servers last; their answers for edits, actions and signatures
    /// go to it.
    pub(crate) lsp_origin: Option<PaneId>,
    /// The last language-server request was a rename: its edits are reported as a rename.
    pub(crate) lsp_rename: bool,
    /// Places to go forward to with Ctrl+Alt+Right, most recent last.
    pub jumps_forward: Vec<Place>,
    /// Tool calls of the agent that are still running.
    pub(crate) agent_jobs: Vec<AgentJob>,
    /// Counts the commands the agent runs, for their end markers.
    /// The robotou server on this machine, for the commands and jobs of a local workspace.
    /// A search of the project's text (`project find`) on its way.
    pub(crate) finding: Option<crate::find_files::Finding>,
    /// A project-wide replacement preview or apply.
    pub(crate) replacing: Option<crate::replace_files::Replacing>,
    /// Changes whenever the local or remote workspace changes, invalidating previews.
    pub(crate) workspace_generation: u64,
    /// Per-path epochs used to notice even an open-then-close between replace preview and apply.
    pub(crate) replace_open_epochs: HashMap<PathBuf, u64>,
    /// The open-file set at the last epoch update.
    pub(crate) replace_known_open: HashSet<PathBuf>,
    pub(crate) agent_commands: crate::agent::CommandTarget,
    pub(crate) local_link: Option<std::sync::Arc<robotou_remote::HostLink>>,
    /// The user was told that the local server runs on a thread of robotou.
    told_on_a_thread: bool,
    /// The `config.toml` text the browser reads its `[browser]` section from.
    pub(crate) browser_config: String,
    /// Validated file-preview commands from the user's `config.toml`.
    #[cfg(feature = "desktop")]
    #[cfg(target_os = "linux")]
    pub(crate) markdown_parent: Option<u32>,
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    pub(crate) markdown_pointer: (u16, u16),
    #[cfg(feature = "desktop")]
    pub(crate) markdown_window: std::sync::Weak<winit::window::Window>,
    #[cfg(feature = "desktop")]
    pub(crate) markdown_edits: Vec<crate::webview::editor::MarkdownEdit>,
    pub(crate) preview_settings: crate::preview::Settings,
    /// App-thread bridge for isolated web preview/editor sessions.
    pub(crate) file_web: crate::file_web::wiring::FileWebCoordinator,
    /// Remote text previews waiting for their first host fetch to open editor buffers.
    pub(crate) pending_web_previews: HashMap<PathBuf, u64>,
    pub(crate) pending_properties: Option<crate::file_actions::Properties>,
    /// A desktop open that is fetching or starting outside the UI thread.
    pub(crate) preview_window: Option<crate::preview::Window>,
    pub(crate) inline_image: Option<Box<crate::preview::inline::Viewer>>,
    pub(crate) image_display: crate::preview::inline::graphics::Display,
    pub(crate) outside_job: Option<crate::preview::OutsideJob>,
    /// Read-only copies opened by desktop programs, kept until this workspace closes.
    pub(crate) outside_copies: Vec<tempfile::TempDir>,
    /// Whether pages the agent reads are shown in a background browser tab (`[agent] show_pages`).
    pub(crate) show_pages: bool,
    /// Remote host profiles and the SSH connection.
    pub(crate) remote: crate::remote::RemoteState,
    #[cfg(target_os = "linux")]
    pub(crate) route_monitor: crate::connections::Monitor,
    /// Marked palette opens waiting for their own remote fetches.
    pub(crate) remote_file_batches: crate::remote_files::RemoteFileBatches,
}

/// Preserve the saved split when the window grows again. Reserve half a
/// narrow window for the central pane, up to 46 columns on larger screens.
fn desktop_dock_widths(width: u16, left: u16, right: u16) -> (u16, u16) {
    let budget = width - width.div_ceil(2).min(46);
    let total = u32::from(left) + u32::from(right);
    if total <= u32::from(budget) {
        return (left, right);
    }
    let left = (u32::from(budget) * u32::from(left) / total) as u16;
    (left, budget - left)
}

#[test]
fn desktop_dock_widths_preserve_workspace_and_restore_saved_sizes() {
    assert_eq!(desktop_dock_widths(150, 28, 40), (28, 40));
    assert_eq!(desktop_dock_widths(74, 28, 40), (15, 22));
    assert_eq!(desktop_dock_widths(73, 0, 40), (0, 36));
    assert_eq!(desktop_dock_widths(73, 40, 0), (36, 0));
    assert_eq!(desktop_dock_widths(0, 0, 0), (0, 0));
    assert_eq!(desktop_dock_widths(1, 28, 40), (0, 0));
    assert_eq!(desktop_dock_widths(80, u16::MAX, u16::MAX), (20, 20));
}

/// Where the parts of the body are drawn for one screen and tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Everything between the tab bar and the status line.
    pub body: Rect,
    /// The left column, ending above any full-width Git panel.
    pub left: Rect,
    /// The agent column on the right. Zero width when hidden.
    pub right: Rect,
    /// The centre area, above the terminal dock.
    pub center: Rect,
    /// The terminal dock at the bottom of the centre column, when shown.
    pub bottom: Option<Rect>,
    /// The files panel, when shown.
    pub files: Option<Rect>,
    /// The git panel, when shown.
    pub git: Option<Rect>,
}

#[test]
fn wide_git_keeps_agent_full_height_and_preserves_space_above() {
    for (height, expected) in [(16, 8), (40, 13)] {
        let body = Rect::new(2, 1, 128, height);
        let left = Rect::new(2, 1, 28, height);
        let middle = Rect::new(30, 1, 60, height);
        let agent = Rect::new(90, 1, 40, height);
        let geo = wide_git_geometry(body, left, middle, agent, 13);
        let git = geo.git.unwrap();
        assert_eq!(git.width, 88);
        assert_eq!(git.height, expected);
        assert_eq!(git.y, geo.center.bottom());
        assert_eq!(git.y, geo.files.unwrap().bottom());
        assert_eq!(git.right(), geo.right.x);
        assert_eq!(geo.right, agent);
    }
}

fn wide_git_geometry(body: Rect, left: Rect, middle: Rect, right: Rect, height: u16) -> Geometry {
    let height = height.clamp(4, body.height.saturating_sub(8).clamp(4, 60));
    let git = Rect::new(
        left.x,
        body.bottom() - height,
        middle.right() - left.x,
        height,
    );
    let files = Rect {
        height: body.height - height,
        ..left
    };
    Geometry {
        body,
        left: files,
        right,
        center: Rect {
            height: files.height,
            ..middle
        },
        bottom: None,
        files: Some(files),
        git: Some(git),
    }
}

impl App {
    /// Builds an app from its parts. Focus starts on the centre and nothing is persisted.
    pub fn assemble(
        ws: Workspace,
        mut panes: HashMap<PaneId, Box<dyn Pane>>,
        docks: DockPanes,
        keymap: Keymap,
        session_name: String,
    ) -> App {
        let local_publication_gate = crate::publication_gate::PublicationGate::default();
        Self::attach_publication_hooks(&local_publication_gate, panes.values_mut());
        let mut app = App {
            ws,
            panes,
            docks,
            focus: Focus::Center,
            application_focused: true,
            modal: None,
            addon_offset: 0,
            boxes: HashMap::new(),
            unresolved_boxes: Vec::new(),
            preserved_box_records: HashMap::new(),
            preserved_session_records: HashMap::new(),
            modal_return: Focus::Center,
            registry: build_registry(),
            plugins: crate::plugins::Plugins::default(),
            keymap,
            prefix: Default::default(),
            mode: Mode::Normal,
            status: None,
            notices: Default::default(),
            desk: crate::desk::State::default(),
            quit: false,
            session_name,
            session_lock: None,
            session_place: None,
            session_reopen: None,
            session_before_host: None,
            session_before_host_lock: None,
            screen: Rect::new(0, 0, 100, 30),
            zoomed: false,
            palette_recent: None,
            changed: false,
            persist: false,
            update_check: None,
            updates: Default::default(),
            changes_job: None,
            switch_to: None,
            last_save: Instant::now(),
            last_editor: None,
            last_sql: None,
            quit_armed: false,
            jobs: Vec::new(),
            transfers: crate::transfer::app::TransferCoordinator::default(),
            #[cfg(target_os = "linux")]
            usb_share: None,
            quark_workspace: Default::default(),
            quark_mount: None,
            local_publication_gate,
            jobs_frame: 0,
            workspace_switch_armed: false,
            handling_input: false,
            detached: false,
            palette_files: None,
            palette_remote_dirs: None,
            palette_symbols: None,
            hidden_docks: Vec::new(),
            git_badge: crate::statusbar::GitPoll::default(),
            reminders: Default::default(),
            sync_view: Default::default(),
            metrics: crate::host_metrics::MetricsPoll::default(),
            status_targets: Vec::new(),
            menu_words: Vec::new(),
            hint_learning: crate::hintbar::Learning::default(),
            hitmap: HitMap::new(),
            hint_targets: Vec::new(),
            palette_targets: (Rect::default(), Vec::new()),
            palette_scrollbar: None,
            palette_scrollbar_drag: None,
            overlay_scrollbar: None,
            overlay_scrollbar_drag: None,
            overlay_scrollbar_content: robotou_core::scrollbar::ScrollContent::new(),
            drag: None,
            scrollbars_drawn: Vec::new(),
            scrollbar_drag: None,
            #[cfg(feature = "desktop")]
            capture: Default::default(),
            #[cfg(feature = "desktop")]
            background_requested: false,
            #[cfg(feature = "desktop")]
            scrollbar_press: None,
            scrollbars: true,
            moving: None,
            hover: None,
            tooltips: true,
            launcher_order: Vec::new(),
            redraw: false,
            press_target: None,
            last_click: None,
            clicks: 0,
            lsp: LspManager::none(),
            recommendations: Default::default(),
            lsp_install_questions: std::collections::VecDeque::new(),
            problems: BTreeMap::new(),
            jumps_back: Vec::new(),
            lsp_origin: None,
            lsp_rename: false,
            jumps_forward: Vec::new(),
            agent_jobs: Vec::new(),
            finding: None,
            replacing: None,
            workspace_generation: 0,
            replace_open_epochs: HashMap::new(),
            replace_known_open: HashSet::new(),
            agent_commands: Default::default(),
            local_link: None,
            told_on_a_thread: false,
            browser_config: String::new(),
            #[cfg(feature = "desktop")]
            #[cfg(target_os = "linux")]
            markdown_parent: None,
            #[cfg(all(feature = "desktop", target_os = "linux"))]
            markdown_pointer: (0, 0),
            #[cfg(feature = "desktop")]
            markdown_window: Default::default(),
            #[cfg(feature = "desktop")]
            markdown_edits: Vec::new(),
            preview_settings: crate::preview::Settings::default(),
            file_web: crate::file_web::wiring::FileWebCoordinator::default(),
            pending_web_previews: HashMap::new(),
            pending_properties: None,
            preview_window: None,
            inline_image: None,
            image_display: Default::default(),
            outside_job: None,
            outside_copies: Vec::new(),
            show_pages: true,
            remote: crate::remote::RemoteState::new(),
            #[cfg(target_os = "linux")]
            route_monitor: Default::default(),
            remote_file_batches: crate::remote_files::RemoteFileBatches::default(),
            debug: crate::debug::DebugState::new(),
            sessions: crate::term_sessions::SessionsState::default(),
        };
        app.tell_sql_panes(false);
        app
    }

    /// Replaces the language manager, e.g. with one that has the user's server table.
    pub fn with_lsp(mut self, lsp: LspManager) -> App {
        self.lsp = lsp;
        self
    }

    /// The default workspace with the given keymap and the files tree at the working
    /// directory. Touches neither the disk nor sessions.
    pub fn fresh(keymap: Keymap, session_name: &str) -> App {
        App::fresh_with(keymap, session_name, &Value::Null)
    }

    /// Like [`App::fresh`], with the files pane built from `files_state` (for its root).
    pub fn fresh_with(keymap: Keymap, session_name: &str, files_state: &Value) -> App {
        let mut ws = Workspace::default_tabs();
        let mut panes: HashMap<PaneId, Box<dyn Pane>> = HashMap::new();
        for tab in &ws.tabs {
            let id = tab.layout.pane_ids()[0];
            panes.insert(id, make_pane(&PaneKind::Editor, &Value::Null));
        }
        // The terminal and the git panel start in the files root; shells and git start on the
        // first render.
        let root_state = serde_json::json!({ "root": files_state.get("root").cloned() });
        let docks = DockPanes {
            files: new_dock(&mut ws, &mut panes, DockKind::Files, files_state),
            git: new_dock(&mut ws, &mut panes, DockKind::Git, &root_state),
            db: {
                let id = ws.alloc_pane_id();
                panes.insert(id, make_pane(&PaneKind::SqlPanel, &Value::Null));
                id
            },
            mail: {
                let id = ws.alloc_pane_id();
                let kind = crate::addons::launcher_panel_kind("mail")
                    .unwrap_or_else(|| crate::addons::mail_kind("panel"));
                panes.insert(id, make_pane(&kind, &Value::Null));
                id
            },
            terminal: new_dock(&mut ws, &mut panes, DockKind::Terminal, &root_state),
            agent: new_dock(&mut ws, &mut panes, DockKind::Agent, &Value::Null),
        };
        App::assemble(ws, panes, docks, keymap, session_name.to_string())
    }

    /// [`App::fresh`] with the built-in keys, the default session name and a files tree of
    /// `root`. Never touches the disk, so it is what the tests use.
    #[cfg(test)]
    pub fn new_with_root(root: &std::path::Path) -> App {
        crate::addons::enable_test_defaults();
        let state = serde_json::json!({ "root": root.to_string_lossy() });
        let mut keymap = Keymap::defaults();
        crate::addons::apply_default_keys(&mut keymap);
        let mut app = App::fresh_with(keymap, "default", &state);
        // Tests read the tree right away, and some delete the fixture next: wait for its
        // listings, which arrive from a worker thread.
        let mut files_pane = robotou_files::FilesPane::from_state(&state);
        assert!(
            files_pane.wait_idle(std::time::Duration::from_secs(10)),
            "the files tree did not load"
        );
        app.panes.insert(app.docks.files, Box::new(files_pane));
        // No shells in tests: the terminal records and echoes what it is sent.
        let terminal = app.docks.terminal;
        app.panes.insert(
            terminal,
            Box::new(robotou_term::TerminalPane::new_detached()),
        );
        // No git in tests either: the panel answers with a fixed message.
        let git = app.docks.git;
        app.panes
            .insert(git, Box::new(robotou_git::GitPane::new_detached()));
        // The agent answers from an empty script unless a test gives it replies, so no test
        // reaches a provider.
        let agent = app.docks.agent;
        let script = robotou_agent::testing::Fake::new();
        app.panes.insert(
            agent,
            Box::new(robotou_agent::AgentPane::with_factory(script.factory(&[]))),
        );
        app
    }

    /// [`App::new_with_root`] with the agent answering from `fake`'s script.
    #[cfg(test)]
    pub fn new_with_agent(root: &std::path::Path, fake: &robotou_agent::testing::Fake) -> App {
        let mut app = App::new_with_root(root);
        let agent = app.docks.agent;
        app.panes.insert(
            agent,
            Box::new(robotou_agent::AgentPane::with_factory(fake.factory(&[]))),
        );
        app
    }

    /// The default workspace over a small fixture project. The fixture is deleted once the
    /// tree has been read, so nothing is left behind.
    #[cfg(test)]
    pub fn new_default() -> App {
        let fixture = crate::tests::Fixture::new();
        App::new_with_root(&fixture.root())
    }

    /// The pane that has focus.
    pub fn focused_id(&self) -> PaneId {
        match self.focus {
            Focus::Center => self.ws.active_tab().focus,
            Focus::Dock(kind) => self.docks.get(kind),
            Focus::Modal => self.modal_pane().unwrap_or(self.ws.active_tab().focus),
        }
    }

    /// Whether `launcher`'s box is open.
    pub fn launcher_open(&self, launcher: Launcher) -> bool {
        self.modal == Some(launcher)
    }

    /// The focused pane of the open box, if one is open.
    pub fn modal_pane(&self) -> Option<PaneId> {
        self.modal
            .and_then(|launcher| self.boxes.get(&launcher))
            .map(|area| area.focus)
    }

    /// Where the open box's panes are drawn (with their headers), for the current screen.
    pub fn box_rects(&self) -> Vec<(PaneId, Rect)> {
        let Some(area) = self.modal.and_then(|launcher| self.boxes.get(&launcher)) else {
            return Vec::new();
        };
        let inner = ui::modal_content(self);
        area.layout.rects(inner)
    }

    /// The layout holding the pane `id`: a box's, else the active tab's.
    pub(crate) fn layout_of_mut(&mut self, id: PaneId) -> &mut Layout {
        match self.box_of(id) {
            Some(launcher) => &mut self.boxes.get_mut(&launcher).expect("found").layout,
            None => &mut self.ws.active_tab_mut().layout,
        }
    }

    /// The box holding the pane `id`, if one does.
    pub fn box_of(&self, id: PaneId) -> Option<Launcher> {
        self.boxes
            .iter()
            .find(|(_, area)| area.layout.contains(id))
            .map(|(launcher, _)| *launcher)
    }

    /// Drops preserved pane bytes only when no unresolved box still owns this ID.
    fn retire_preserved_session_record(&mut self, id: PaneId) {
        if !self
            .unresolved_boxes
            .iter()
            .any(|record| record.layout.contains(id))
        {
            self.preserved_session_records.remove(&id);
        }
    }

    /// A blank SQL console, told whether the workspace is on a host. Not placed yet.
    fn new_blank_console(&mut self) -> PaneId {
        let id = self.ws.alloc_pane_id();
        self.panes
            .insert(id, Box::new(crate::panes::sql::SqlPane::blank_console()));
        let remote = self.remote.workspace.is_some();
        self.tell_sql_panes(remote);
        id
    }

    /// `launcher`'s box, made the first time (or again when its panes are gone).
    pub(crate) fn ensure_box(&mut self, launcher: Launcher) -> &mut BoxArea {
        let whole = self.boxes.get(&launcher).is_some_and(|area| {
            area.layout
                .pane_ids()
                .iter()
                .all(|id| self.panes.contains_key(id))
        });
        if !whole {
            let area = match launcher {
                Launcher::Db => {
                    let console = self.new_blank_console();
                    // The databases list has the focus first, as the panel had.
                    BoxArea::beside(self.docks.db, &[console], self.docks.db)
                }
                // Never adopt a saved layout's inert OTP record as the live box.
                Launcher::Otp => {
                    let id = self.ws.alloc_pane_id();
                    self.panes
                        .insert(id, make_pane(&PaneKind::Otp, &Value::Null));
                    BoxArea::leaf(id)
                }
                Launcher::Addon(alias) => {
                    let panel_kind = crate::addons::launcher_panel_kind(alias)
                        .unwrap_or_else(|| PaneKind::Placeholder(alias.to_string()));
                    let panel = self
                        .panes
                        .iter()
                        .find_map(|(id, pane)| {
                            (crate::addons::canonical_kind(pane.kind()) == panel_kind)
                                .then_some(*id)
                        })
                        .unwrap_or_else(|| {
                            let id = self.ws.alloc_pane_id();
                            self.panes.insert(id, make_pane(&panel_kind, &Value::Null));
                            id
                        });
                    BoxArea::beside(panel, &[], panel)
                }
                Launcher::Settings | Launcher::Sessions => {
                    let kind = if launcher == Launcher::Sessions {
                        PaneKind::Sessions
                    } else {
                        PaneKind::Settings
                    };
                    let id = self.ws.alloc_pane_id();
                    self.panes.insert(id, make_pane(&kind, &Value::Null));
                    BoxArea::leaf(id)
                }
                Launcher::Messages | Launcher::Support => {
                    let id = self.ws.alloc_pane_id();
                    self.panes
                        .insert(id, Box::new(crate::information::Info::new(launcher)));
                    BoxArea::leaf(id)
                }
                Launcher::History => {
                    let id = self.ws.alloc_pane_id();
                    let state = serde_json::json!({ "root": self.local_root().to_string_lossy() });
                    self.panes
                        .insert(id, make_pane(&PaneKind::GitHistory, &state));
                    BoxArea::leaf(id)
                }
            };
            self.boxes.insert(launcher, area);
        }
        self.boxes.get_mut(&launcher).expect("made above")
    }

    /// Opens `launcher`'s box and gives it the focus.
    pub fn open_modal(&mut self, launcher: Launcher) {
        if launcher == Launcher::Otp {
            if self.desk.otp_elsewhere {
                self.notify(t!("OTP is open in another window"));
                return;
            }
            #[cfg(any(target_os = "linux", windows))]
            if self.desk.secondary && self.desk.parked && !self.boxes.contains_key(&launcher) {
                self.desk.request_otp = true;
                return;
            }
        }
        if self.modal == Some(Launcher::Sessions) && launcher != Launcher::Sessions {
            self.close_modal();
        }
        self.ensure_box(launcher);
        if self.focus != Focus::Modal {
            self.modal_return = self.focus;
        }
        if self.modal != Some(launcher) {
            self.addon_offset = 0;
        }
        self.modal = Some(launcher);
        self.focus = Focus::Modal;
        if launcher == Launcher::Sessions {
            self.sync_session_browser();
            self.refresh_sessions();
        }
    }

    /// `git history [commit]`: the history box, read again, with `commit` chosen when given.
    pub(crate) fn open_git_history(&mut self, args: &[String]) {
        // A box made for another workspace's repository is made again for this one.
        let root = self.local_root().to_string_lossy().into_owned();
        let stale = self.boxes.get(&Launcher::History).is_some_and(|area| {
            area.layout.pane_ids().iter().any(|id| {
                self.panes
                    .get(id)
                    .is_some_and(|pane| pane.save_state()["root"].as_str() != Some(root.as_str()))
            })
        });
        if stale {
            if let Some(area) = self.boxes.remove(&Launcher::History) {
                for id in area.layout.pane_ids() {
                    self.panes.remove(&id);
                }
            }
        }
        let fresh = !self.boxes.contains_key(&Launcher::History);
        self.open_modal(Launcher::History);
        if fresh && args.is_empty() {
            // A new box reads the history as it is first drawn.
            return;
        }
        let ids = self
            .boxes
            .get(&Launcher::History)
            .map(|area| area.layout.pane_ids())
            .unwrap_or_default();
        for id in ids {
            let mut ctx = robotou_core::Ctx::new();
            if let Some(pane) = self.panes.get_mut(&id) {
                pane.run_command("git.history", args, &mut ctx);
            }
            self.process_pane_requests(id, ctx.take_requests());
        }
    }

    /// Closes the open box; the focus goes back where it was.
    pub fn close_modal(&mut self) {
        if self.modal == Some(Launcher::Sessions) {
            // Drop the transient inventory, filter, marks and pending questions.
            if let Some(area) = self.boxes.remove(&Launcher::Sessions) {
                self.panes.remove(&area.focus);
            }
        }
        if self.modal.take().is_some() && self.focus == Focus::Modal {
            self.focus = match self.modal_return {
                Focus::Modal => Focus::Center,
                other => other,
            };
        }
    }

    pub(crate) fn host_addon_launcher(addon: &str, launcher: &str) -> Option<Launcher> {
        crate::addons::launcher(addon, launcher)?
            .aliases
            .into_iter()
            .find_map(Launcher::from_label)
    }

    pub(crate) fn addon_launcher_open(&self, addon: &str, launcher: &str) -> bool {
        Self::host_addon_launcher(addon, launcher).is_some_and(|host| self.modal == Some(host))
    }

    pub(crate) fn toggle_addon_launcher(&mut self, addon: &str, launcher: &str) {
        let open =
            Self::host_addon_launcher(addon, launcher).is_some_and(|host| self.modal == Some(host));
        if open {
            self.close_modal();
        } else {
            if let Err(e) = self.activate_addon_launcher(addon, launcher, false) {
                self.notify(e.to_string());
            }
        }
    }

    pub(crate) fn activate_addon_launcher(
        &mut self,
        addon: &str,
        launcher: &str,
        confirmed: bool,
    ) -> anyhow::Result<()> {
        self.launch_addon(addon, launcher, confirmed, None)
    }

    pub(crate) fn launch_addon(
        &mut self,
        addon: &str,
        launcher: &str,
        confirmed: bool,
        new_item: Option<&'static str>,
    ) -> anyhow::Result<()> {
        let addon_id =
            crate::addons::id(addon).with_context(|| t!("no add-on named {addon}", addon))?;
        let (title, registered, known) = crate::addons::registry()
            .lock()
            .map(|registry| {
                registry
                    .descriptor(&addon_id)
                    .map_or((addon, false, false), |descriptor| {
                        (
                            descriptor.title,
                            true,
                            descriptor
                                .launchers
                                .iter()
                                .any(|item| item.id.as_str() == launcher),
                        )
                    })
            })
            .unwrap_or((addon, false, false));
        if !registered {
            let mut shown = addon.to_string();
            if let Some(first) = shown.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            bail!(t!(
                "The {addon} add-on is not included in this build.",
                addon = shown
            ));
        }
        if !known {
            bail!(t!("Add-on unavailable: {addon}", addon));
        }
        let title = robotou_core::i18n::tr(title);
        if !crate::addons::is_enabled(addon) {
            if !confirmed {
                let question = robotou_core::Confirm {
                    title: t!("Enable add-on {name}?", name = title),
                    message: t!("This add-on is disabled for this profile."),
                    items: vec![title.to_string()],
                    yes: t!("Enable"),
                    command: new_item.unwrap_or("addon.launch").into(),
                    args: if new_item.is_some() {
                        Vec::new()
                    } else {
                        vec![addon.to_string(), launcher.to_string()]
                    },
                };
                if let Some(command) = new_item {
                    self.ask_then(
                        question,
                        crate::confirm::Then::NewItem {
                            addon: addon.to_string(),
                            launcher: launcher.to_string(),
                            command,
                        },
                    );
                } else {
                    self.ask(question);
                }
                return Ok(());
            }
            crate::addons::persist_enablement(addon, true).map_err(anyhow::Error::msg)?;
            crate::addons::set_runtime_enabled(addon, true).map_err(anyhow::Error::msg)?;
            self.reconcile_addon_panes(addon);
        }
        let descriptor = crate::addons::launcher(addon, launcher)
            .context(t!("Add-on unavailable: {addon}", addon))?;
        let host = Self::host_addon_launcher(addon, launcher)
            .context(t!("Add-on unavailable: {addon}", addon))?;
        self.open_modal(host);
        // Use the open form or selected calendar slot as-is. A normal launcher
        // refresh would reset that selection before the form could use it.
        if let Some(command) = new_item {
            return self.open_addon_main(&addon_id, &descriptor.id, command, &[]);
        }
        if let Some(command) = descriptor.layout.activate_command {
            self.run_addon_panel_command(addon, &descriptor.layout.panel, command, &[]);
        }
        Ok(())
    }

    fn run_addon_panel_command(
        &mut self,
        addon: &str,
        panel_view: &robotou_addon_api::ViewId,
        command: &str,
        args: &[String],
    ) {
        let panel = self.panes.iter().find_map(|(id, pane)| {
            match crate::addons::canonical_kind(pane.kind()) {
                PaneKind::Addon {
                    addon: pane_addon,
                    view,
                } if pane_addon.as_str() == addon && &view == panel_view => Some(*id),
                _ => None,
            }
        });
        let Some(panel) = panel else { return };
        let mut ctx = Ctx::new();
        if let Some(pane) = self.panes.get_mut(&panel) {
            pane.run_command(command, args, &mut ctx);
        }
        self.process_pane_requests(panel, ctx.take_requests());
    }

    pub(crate) fn reconcile_addon_panes(&mut self, enabled: &str) {
        let replacements: Vec<(PaneId, PaneKind, Value)> = self
            .panes
            .iter()
            .filter_map(|(id, pane)| {
                let kind = crate::addons::canonical_kind(pane.kind());
                let PaneKind::Addon { addon, .. } = &kind else {
                    return None;
                };
                (addon.as_str() == enabled).then(|| (*id, kind, pane.save_state()))
            })
            .collect();
        for (id, kind, state) in replacements {
            if kind == crate::addons::canonical_kind(PaneKind::Otp)
                && !self
                    .boxes
                    .get(&Launcher::Otp)
                    .is_some_and(|area| area.focus == id)
            {
                continue;
            }
            self.panes.insert(id, make_pane(&kind, &state));
        }
    }

    /// A launcher clicked or its key: opens its box, or closes it when it is the one open.
    pub fn toggle_modal(&mut self, launcher: Launcher) {
        if self.modal == Some(launcher) {
            self.close_modal();
        } else if let Some((addon, contributed)) =
            crate::addons::launcher_for_alias(launcher.label())
        {
            self.toggle_addon_launcher(addon.as_str(), contributed.id.as_str());
        } else {
            self.open_modal(launcher);
        }
    }

    /// Keeps the open box and the focus together: the box closes when anything moves the focus
    /// out of it, and a focus left in a closed box goes back to the main area.
    pub fn settle_modal(&mut self) {
        match (self.modal, self.focus) {
            (Some(_), focus) if focus != Focus::Modal => self.close_modal(),
            (None, Focus::Modal) => self.focus = Focus::Center,
            _ => {}
        }
    }

    /// The kind of the focused pane.
    pub fn focused_kind(&self) -> PaneKind {
        self.panes
            .get(&self.focused_id())
            .map(|p| p.kind())
            .unwrap_or(PaneKind::Placeholder("none".into()))
    }

    /// Pane ids in number order: visible left docks, centre panes, then terminal and agent.
    /// The number plus one is what the pane header shows and `pane.focus` accepts.
    pub fn numbered_panes(&self) -> Vec<PaneId> {
        let tab = self.ws.active_tab();
        let mut out = Vec::new();
        if tab.docks.files {
            out.push(self.docks.files);
        }
        if tab.docks.git {
            out.push(self.docks.git);
        }
        out.extend(tab.layout.pane_ids());
        if tab.docks.terminal {
            out.push(self.docks.terminal);
        }
        if tab.docks.agent {
            out.push(self.docks.agent);
        }
        out
    }

    /// Where the parts of the body are drawn for a screen of size `screen`.
    pub fn geometry(&self, screen: Rect) -> Geometry {
        let body = ui::workspace_regions(screen, self).body;
        let tab = self.ws.active_tab();
        let sizes = self.ws.docks;
        let left_w = if tab.docks.files || tab.docks.git {
            sizes.left_width
        } else {
            0
        };
        let right_w = if tab.docks.agent {
            sizes.right_width
        } else {
            0
        };
        let desktop = robotou_core::graphics::cell_size().is_some();
        let (left_w, right_w) = if desktop {
            desktop_dock_widths(body.width, left_w, right_w)
        } else {
            (left_w, right_w)
        };
        let [left, middle, right] = RLayout::horizontal([
            Constraint::Length(left_w),
            Constraint::Min(0),
            Constraint::Length(right_w),
        ])
        .areas(body);
        // With no terminal below the editor, give history room for branch
        // labels and commit titles. Leave the Agent column at full height.
        if desktop
            && tab.docks.files
            && tab.docks.git
            && !tab.docks.terminal
            && body.height >= 16
            && middle.right() - left.x >= 50
        {
            return wide_git_geometry(body, left, middle, right, sizes.git_height);
        }
        let (center, bottom) = if tab.docks.terminal {
            let height = if desktop {
                sizes
                    .bottom_height
                    .min(middle.height - middle.height.div_ceil(2).min(8))
            } else {
                sizes.bottom_height
            };
            let [center, bottom] =
                RLayout::vertical([Constraint::Min(0), Constraint::Length(height)]).areas(middle);
            (center, Some(bottom))
        } else {
            (middle, None)
        };
        let (files, git) = match (tab.docks.files, tab.docks.git) {
            (true, true) => {
                let (files, git) = split_rect(left, SplitDir::Down, sizes.left_split);
                (Some(files), Some(git))
            }
            (true, false) => (Some(left), None),
            (false, true) => (None, Some(left)),
            (false, false) => (None, None),
        };
        Geometry {
            body,
            left,
            right,
            center,
            bottom,
            files,
            git,
        }
    }

    /// Gives the terminal pane its real body size before a command can start or attach a session.
    /// Geometry is computed as if the dock were visible, then pane chrome and its sub-tab strip
    /// are removed.
    pub(crate) fn sync_terminal_size(&mut self) {
        if self.screen.is_empty() {
            return;
        }
        let was_visible = DockKind::Terminal.visible(self.ws.active_tab());
        DockKind::Terminal.set_visible(self.ws.active_tab_mut(), true);
        let geometry = self.geometry(self.screen);
        DockKind::Terminal.set_visible(self.ws.active_tab_mut(), was_visible);
        let Some(bottom) = geometry.bottom else {
            return;
        };
        let inner = ui::chrome(bottom, geometry.body).inner;
        let args = [
            inner.height.saturating_sub(1).to_string(),
            inner.width.to_string(),
        ];
        if let Some(pane) = self.panes.get_mut(&self.docks.terminal) {
            pane.run_command("term.resize", &args, &mut Ctx::new());
        }
    }

    pub(crate) fn fullscreen_preview(&self) -> bool {
        self.focus == Focus::Center
            && self
                .panes
                .get(&self.focused_id())
                .is_some_and(|pane| pane.fullscreen_preview())
    }

    /// Rectangles of every visible pane for a screen of size `screen`.
    pub fn pane_rects(&self, screen: Rect) -> Vec<(PaneId, Rect)> {
        let tab = self.ws.active_tab();
        let geo = self.geometry(screen);
        if self.fullscreen_preview() || (self.zoomed && self.focus == Focus::Center) {
            return vec![(tab.focus, geo.body)];
        }
        let mut out = Vec::new();
        if let Some(rect) = geo.files {
            out.push((self.docks.files, rect));
        }
        if let Some(rect) = geo.git {
            out.push((self.docks.git, rect));
        }
        out.extend(tab.layout.rects(geo.center));
        if let Some(rect) = geo.bottom {
            out.push((self.docks.terminal, rect));
        }
        if tab.docks.agent {
            out.push((self.docks.agent, geo.right));
        }
        out
    }

    /// The dividers the user can drag on a screen of size `screen`, each with its 2-cell
    /// boundary and the area it divides. Empty while a pane is zoomed.
    pub fn dividers(&self, screen: Rect) -> Vec<(DividerId, Rect, Rect)> {
        if self.fullscreen_preview() || (self.zoomed && self.focus == Focus::Center) {
            return Vec::new();
        }
        let tab = self.ws.active_tab();
        let geo = self.geometry(screen);
        let body = geo.body;
        let mut out = Vec::new();
        if geo.left.width >= 2 && (tab.docks.files || tab.docks.git) {
            // The left column's right border.
            let boundary = Rect {
                x: geo.left.right() - 1,
                width: 1,
                ..geo.left
            };
            out.push((DividerId::LeftWidth, boundary, body));
        }
        if let (Some(files), Some(git)) = (geo.files, geo.git) {
            let boundary = Rect { height: 1, ..git };
            let area = Rect {
                y: files.y,
                height: git.bottom() - files.y,
                ..git
            };
            let divider = if git.width > files.width {
                DividerId::GitHeight
            } else {
                DividerId::LeftSplit
            };
            out.push((divider, boundary, area));
        }
        if geo.right.width >= 2 && tab.docks.agent {
            // The centre column's right border.
            let boundary = Rect {
                x: geo.right.x.saturating_sub(1),
                width: 1,
                ..body
            };
            out.push((DividerId::RightWidth, boundary, body));
        }
        if let Some(bottom) = geo.bottom {
            // The terminal's header row.
            let boundary = Rect {
                y: bottom.y,
                height: 1,
                ..geo.center
            };
            out.push((DividerId::BottomHeight, boundary, body));
        }
        for (path, dir, boundary, area) in tab.layout.dividers(geo.center) {
            out.push((DividerId::Split { path, dir }, boundary, area));
        }
        out
    }

    /// Periodic work: pane ticks, status expiry and autosave. Returns true when the screen
    /// needs a redraw.
    pub fn tick(&mut self) -> bool {
        self.refresh_replace_open_epochs();
        let mut dirty = self.poll_git_badge();
        #[cfg(feature = "desktop")]
        {
            dirty |= self.poll_markdown_edits();
        }
        #[cfg(feature = "desktop")]
        if let Some(result) = self.capture.poll() {
            match result {
                Err(message) => self.record_notice_from(
                    message,
                    true,
                    "capture".into(),
                    t!("Screenshot"),
                    "Screenshot",
                ),
                Ok(crate::capture::Output::Otp(image)) => self.review_capture(image),
                Ok(crate::capture::Output::Message(message)) if !message.is_empty() => self
                    .record_notice_from(
                        message,
                        false,
                        "capture".into(),
                        t!("Screenshot"),
                        "Screenshot",
                    ),
                _ => {}
            }
            dirty = true;
        }
        if let Some((module, message)) = self.reminders.poll() {
            self.record_notice_from(
                message,
                false,
                "reminders".into(),
                robotou_core::i18n::tr(module).into(),
                module,
            );
            dirty = true;
        }
        dirty |= self.poll_properties();
        dirty |= self.poll_host_metrics();
        dirty |= self.poll_plugins();
        dirty |= self.hover_tick(Instant::now());
        if let Some(pane) = self.panes.get_mut(&self.docks.files) {
            let mut ctx = Ctx::new();
            pane.run_command(
                "files.workspace_generation",
                &[self.workspace_generation.to_string()],
                &mut ctx,
            );
        }
        let mut db_panel = None;
        let mut schemas = Vec::new();
        let mut connected = Vec::new();
        let mut pane_requests = Vec::new();
        let memo_open = !self.desk.parked && self.modal == Some(Launcher::Addon("memo"));
        let memo_root = (memo_open && self.remote.workspace.is_none()).then(|| self.files_root());
        let mail_box = self.boxes.get(&Launcher::Mail);
        for (id, pane) in &mut self.panes {
            let mut ctx = Ctx::new();
            if let Some(memo) =
                (pane.as_mut() as &mut dyn std::any::Any).downcast_mut::<crate::memo::Notebook>()
            {
                memo.set_preview_visible(memo_open);
                dirty |= memo.preview_workspace(memo_root.as_deref());
            }
            if pane.kind() == PaneKind::Mail {
                pane.set_preview_visible(
                    !self.desk.parked
                        && self.modal == Some(Launcher::Mail)
                        && mail_box.is_some_and(|b| b.layout.shows(*id)),
                );
            }
            if matches!(pane.kind(), PaneKind::Preview | PaneKind::Editor) {
                pane.set_preview_visible(
                    !self.desk.parked && self.ws.active_tab().layout.shows(*id),
                );
            }
            dirty |= pane.tick_ctx(&mut ctx);
            if let Some(sql) = (pane.as_mut() as &mut dyn std::any::Any)
                .downcast_mut::<crate::panes::sql::SqlPane>()
            {
                if *id == self.docks.db {
                    db_panel = Some(sql);
                } else {
                    sql.collect_schemas(&mut schemas, &mut connected);
                }
            }
            pane_requests.push((*id, ctx.take_requests()));
        }
        if let Some(panel) = db_panel {
            for (path, schema) in schemas {
                panel.show_schema(path, schema);
            }
            dirty |= panel.clear_closed_schemas(&connected);
        }
        for (id, requests) in pane_requests {
            self.process_pane_requests(id, requests);
        }
        dirty |= self.poll_updates();
        if let Some(check) = &self.update_check {
            match check.try_recv() {
                Ok((message, installed)) => {
                    self.updates.restart |= installed;
                    self.notify(message);
                    self.update_check = None;
                    dirty = true;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.update_check = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Mode::Ports(state) = &mut self.mode {
            // The forwards' states change too (starting, up, retrying): redraw now and then.
            if state.poll() {
                self.remote.known_ports = state.listening.clone();
                dirty = true;
            }
        }
        dirty |= self.tell_on_a_thread(robotou_server::local::why_on_a_thread());
        dirty |= self.poll_palette();
        dirty |= self.poll_remote();
        #[cfg(target_os = "linux")]
        {
            dirty |= self.poll_route_monitor();
        }
        dirty |= self.poll_workspace_drive();
        dirty |= self.poll_quark_mount();
        #[cfg(target_os = "linux")]
        {
            dirty |= self.poll_usb_share();
        }
        dirty |= self.poll_quark();
        if let Mode::Usb(state) = &mut self.mode {
            if state.poll() | state.probe.poll(self.remote.connection.as_ref()) {
                self.overlay_scrollbar_content.changed();
                dirty = true;
            }
        }
        dirty |= self.poll_transfers();
        dirty |= self.poll_changes();
        dirty |= self.poll_finding();
        dirty |= self.poll_replacing();
        dirty |= self.poll_lsp();
        dirty |= self.show_next_lsp_install_question();
        dirty |= self.poll_debug();
        dirty |= self.poll_sessions();
        dirty |= self.poll_host_sessions();
        dirty |= self.poll_agent_jobs();
        {
            let workspace =
                crate::file_web::session::WorkspaceGeneration(self.workspace_generation);
            if self.file_web.workspace() != workspace {
                self.pending_web_previews.clear();
                for document in self.file_web.document_refs() {
                    for pane in self.panes.values_mut() {
                        pane.revoke_web_document(document);
                    }
                }
                self.file_web.switch_workspace(workspace);
            }
            let (file_web, panes, remote) = (&mut self.file_web, &mut self.panes, &mut self.remote);
            let mut bridge = crate::file_web::wiring::PaneBridge {
                panes,
                remote,
                workspace_generation: self.workspace_generation,
                publication_gate: self.local_publication_gate.shared_for_file_web(),
            };
            let mut ctx = Ctx::new();
            dirty |= file_web.poll(&mut bridge, &mut ctx);
            self.process_requests(ctx.take_requests());
        }
        dirty |= self.poll_inline_image();
        dirty |= self.poll_preview_window();
        dirty |= self.poll_outside_open();
        dirty |= self.poll_jobs();
        dirty |= self.notices.expire(Instant::now());
        if self
            .status
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= STATUS_TTL)
        {
            self.status = None;
            dirty = true;
        }
        if self.changed && self.last_save.elapsed() >= AUTOSAVE_EVERY {
            self.last_save = Instant::now();
            if let Err(err) = self.save_now() {
                tracing::warn!("autosave failed: {err:#}");
                self.alert(t!("autosave failed: {err}", err));
            } else {
                self.changed = false;
            }
            dirty = true;
        }
        dirty
    }

    /// Handles one key press according to the current mode.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if self.inline_image.is_none() {
            let Some(key) = self
                .prefix
                .translate(key, &self.keymap, self.focused_kind().context())
            else {
                return;
            };
            self.dispatch_key(key);
            return;
        }
        self.prefix.pending = false;
        self.dispatch_key(key);
    }

    fn dispatch_key(&mut self, key: KeyEvent) {
        if let Some(viewer) = &mut self.inline_image {
            if self
                .keymap
                .lookup(&key, None)
                .is_some_and(|b| matches!(b.command.as_str(), "app.detach" | "app.quit"))
            {
                self.inline_image = None;
            } else {
                if viewer.key(key) {
                    self.inline_image = None;
                }
                return;
            }
        }
        if key.kind == KeyEventKind::Release {
            return;
        }
        let outer = !self.handling_input;
        if outer {
            self.begin_input(
                self.preserves_quit_confirmation(&key),
                self.preserves_workspace_switch_confirmation(&key),
            );
        }
        self.hide_tooltip();
        self.changed = true;
        self.settle_modal();
        match &self.mode {
            Mode::Normal => self.handle_normal_key(key),
            Mode::Palette(_) => self.handle_palette_key(key),
            Mode::HostPicker(_) => self.handle_host_picker_key(key),
            Mode::Ports(_) => self.handle_ports_key(key),
            Mode::Lsp(_) => self.lsp_manager_key(key),
            Mode::SessionLabel(_) => self.session_label_key(key),
            Mode::HostSessions(_) => self.host_session_key(key),
            Mode::Devices(_) => self.device_key(key, None),
            Mode::Quark(_) => self.handle_quark_key(key),
            Mode::Usb(_) => self.handle_usb_key(key),
            Mode::Workspaces(_) => self.handle_workspace_picker_key(key),
            Mode::Context(_) => self.handle_context_key(key),
            Mode::Password(_) => self.handle_password_key(key),
            Mode::HostKey(_) => self.handle_host_key_key(key),
            Mode::Confirm(_) => self.handle_confirm_key(key),
            Mode::TransferConfirm(_) => self.handle_transfer_confirm_key(key),
            Mode::SyncCenter(_) => self.sync_center_key(key),
            Mode::Jobs(_) => self.handle_jobs_key(key),
            #[cfg(target_os = "linux")]
            Mode::Connections(_) => self.connection_key(key),
            Mode::Metrics(_) => self.handle_metrics_card_key(key),
        }
        self.note_editor_focus();
        if outer {
            self.finish_input();
        }
    }

    pub(crate) fn handling_input(&self) -> bool {
        self.handling_input
    }

    pub(crate) fn begin_input(&mut self, preserve_quit: bool, preserve_switch: bool) {
        debug_assert!(!self.handling_input);
        self.handling_input = true;
        self.recommendations.interrupt_review();
        if !preserve_quit {
            self.quit_armed = false;
        }
        if !preserve_switch {
            self.workspace_switch_armed = false;
        }
    }

    pub(crate) fn finish_input(&mut self) {
        self.handling_input = false;
    }

    /// Whether this key continues the same quit action rather than taking its question back.
    fn preserves_quit_confirmation(&self, key: &KeyEvent) -> bool {
        if self.keymap.lookup(key, None).is_some_and(|binding| {
            matches!(binding.command.as_str(), "app.quit" | "app.detach")
                || (self.quit_armed
                    && binding.command.as_str() == "menu.bar"
                    && binding.args.first().is_some_and(|arg| arg == "0"))
        }) {
            return true;
        }
        let Mode::Context(menu) = &self.mode else {
            return false;
        };
        let KeyCode::Char(c) = key.code else {
            return false;
        };
        menu.items.iter().any(|item| {
            item.key == c.to_string() && matches!(item.command.as_str(), "app.quit" | "app.detach")
        })
    }

    /// Whether this key continues choosing another workspace.
    fn preserves_workspace_switch_confirmation(&self, key: &KeyEvent) -> bool {
        (key.code == KeyCode::Enter && matches!(self.mode, Mode::Workspaces(_)))
            || self.keymap.lookup(key, None).is_some_and(|binding| {
                self.workspace_switch_armed && binding.command.as_str() == "workspace.pick"
            })
    }

    /// Remembers the centre editor that has focus, so that `open` goes there.
    fn note_editor_focus(&mut self) {
        if self.focus != Focus::Center {
            return;
        }
        let id = self.focused_id();
        match self.panes.get(&id).map(|p| p.kind()) {
            Some(PaneKind::Editor) => self.last_editor = Some(id),
            Some(PaneKind::Sql) => self.last_sql = Some(id),
            _ => {}
        }
    }

    /// Pasted text goes to the focused editor as one insert, or to the focused terminal.
    pub fn handle_paste(&mut self, text: &str) {
        self.prefix.pending = false;
        if self.inline_image.is_some() {
            return;
        }
        self.recommendations.interrupt_review();
        self.changed = true;
        if let Mode::Lsp(state) = &mut self.mode {
            state.insert(text);
            self.overlay_scrollbar_content.changed();
            return;
        }
        if let Mode::SessionLabel(editor) = &mut self.mode {
            editor.insert(text);
            return;
        }
        if let Mode::HostSessions(state) = &mut self.mode {
            state.insert(text);
            self.overlay_scrollbar_content.changed();
            return;
        }
        if let Mode::Devices(state) = &mut self.mode {
            state.paste(text);
            return;
        }
        if let Mode::Quark(state) = &mut self.mode {
            state.paste(text);
            self.overlay_scrollbar_content.changed();
            return;
        }
        if let Mode::Usb(state) = &mut self.mode {
            state.paste(text);
            self.overlay_scrollbar_content.changed();
            return;
        }
        if matches!(self.mode, Mode::Palette(_)) {
            self.paste_in_palette(text);
            return;
        }
        if let Mode::Password(state) = &mut self.mode {
            state.paste(text);
            return;
        }
        if !matches!(self.mode, Mode::Normal) {
            return;
        }
        let id = self.focused_id();
        let mut ctx = Ctx::new();
        if self
            .panes
            .get_mut(&id)
            .is_some_and(|pane| pane.popup_paste(text, &mut ctx) == Handled::Yes)
        {
            self.process_pane_requests(id, ctx.take_requests());
            self.refresh_replace_open_epochs();
            return;
        }
        if id == self.docks.files && self.focused_kind() == PaneKind::Files {
            if let Err(err) = self.paste_file_text(text) {
                self.alert(err.to_string());
            }
            return;
        }
        if let Some(pane) = self.panes.get_mut(&id) {
            let command = match pane.kind() {
                PaneKind::Editor | PaneKind::Sql | PaneKind::Settings => "editor.insert_text",
                PaneKind::Terminal => "term.paste",
                PaneKind::Agent => "agent.paste",
                PaneKind::Otp => "otp.paste",
                PaneKind::Mail | PaneKind::MailPanel => "mail.paste",
                _ => return,
            };
            pane.run_command(command, &[text.to_string()], &mut ctx);
        }
        self.process_pane_requests(id, ctx.take_requests());
    }

    /// Whether the hint row is shown (`[ui] hints` is not "off").
    pub fn hint_row(&self) -> bool {
        self.prefix.pending || self.hint_learning.mode != crate::hintbar::HintsMode::Off
    }

    pub fn handle_normal_key(&mut self, key: KeyEvent) {
        crate::hintbar::learn(self, &key);
        if self.dispatch_popup_to_pane(key) == Handled::Yes {
            return;
        }
        let context = self.focused_kind().context().to_string();
        let hit = self
            .keymap
            .lookup(&key, Some(&context))
            .map(|b| (b.command.0.clone(), b.args.clone()));
        if let Some((id, args)) = hit {
            // The key is the pane's after all (the shell's Ctrl+B in the VS Code preset).
            if id == "pane.key" {
                self.dispatch_to_pane(key);
                return;
            }
            if let Some(pane) = self.panes.get_mut(&self.focused_id()) {
                pane.app_key(key);
            }
            // Ctrl+F4 closes the file tab while the editor has several; with one file it closes
            // the pane, as it always did.
            if id == "editor.close_tab" && self.focused_sub_tab_count() <= 1 {
                self.run_command("pane.close", Vec::new());
            } else {
                self.run_command(&id, args);
            }
            return;
        }
        let handled = self.dispatch_to_pane(key);
        // Esc the box's pane does not use closes the box, once its pane lets it go.
        if handled == Handled::No
            && key.code == KeyCode::Esc
            && self.focus == Focus::Modal
            && self.allow_leave_focused()
        {
            self.close_modal();
        }
    }

    /// Sub-tabs (open files) of the focused pane; 0 for a pane without any.
    pub(crate) fn focused_sub_tab_count(&self) -> usize {
        self.panes
            .get(&self.focused_id())
            .map_or(0, |pane| pane.sub_tab_count())
    }

    fn dispatch_popup_to_pane(&mut self, key: KeyEvent) -> Handled {
        let id = self.focused_id();
        let mut ctx = Ctx::new();
        let handled = self
            .panes
            .get_mut(&id)
            .map_or(Handled::No, |pane| pane.popup_key(key, &mut ctx));
        self.process_pane_requests(id, ctx.take_requests());
        self.refresh_replace_open_epochs();
        handled
    }

    fn dispatch_to_pane(&mut self, key: KeyEvent) -> Handled {
        let id = self.focused_id();
        let mut ctx = Ctx::new();
        let handled = self
            .panes
            .get_mut(&id)
            .map_or(Handled::No, |pane| pane.handle_key(key, &mut ctx));
        self.process_pane_requests(id, ctx.take_requests());
        self.refresh_replace_open_epochs();
        handled
    }

    /// Alt+←/→: the focused pane's next or previous sub-tab; past its last or first one, the
    /// next or previous pane of its stack in the main area.
    fn step_subtab(&mut self, step: i32) {
        let in_stack = self.focus == Focus::Center && {
            let tab = self.ws.active_tab();
            tab.layout.stack_of(tab.focus).len() > 1
        };
        if in_stack {
            let (count, active) = self
                .panes
                .get(&self.focused_id())
                .map_or((0, 0), |p| (p.sub_tab_count(), p.active_sub_tab()));
            let at_end = if step > 0 {
                active + 1 >= count
            } else {
                active == 0
            };
            if count <= 1 || at_end {
                self.step_stack(step);
                return;
            }
        }
        self.send_subtab(PaneEvent::SubTab(step));
    }

    /// Shows and focuses the next (`step` 1) or previous (-1) pane of the focused stack, round.
    fn step_stack(&mut self, step: i32) {
        let focus = self.focused_id();
        let stack = match self.focus {
            Focus::Center => self.ws.active_tab().layout.stack_of(focus),
            Focus::Modal => self
                .modal
                .and_then(|launcher| self.boxes.get(&launcher))
                .map(|area| area.layout.stack_of(focus))
                .unwrap_or_default(),
            Focus::Dock(_) => return,
        };
        if stack.len() < 2 {
            return;
        }
        let at = stack.iter().position(|p| *p == focus).unwrap_or(0) as i32;
        let next = stack[(at + step).rem_euclid(stack.len() as i32) as usize];
        self.focus_pane(next);
    }

    pub(crate) fn attach_publication_hooks<'a>(
        gate: &crate::publication_gate::PublicationGate,
        panes: impl IntoIterator<Item = &'a mut Box<dyn Pane>>,
    ) {
        let hook = gate.editor_hook();
        for pane in panes {
            pane.set_dirty_path_hook(Some(hook.clone()));
        }
    }

    pub(crate) fn insert_pane(
        &mut self,
        id: PaneId,
        mut pane: Box<dyn Pane>,
    ) -> Option<Box<dyn Pane>> {
        pane.set_dirty_path_hook(Some(self.local_publication_gate.editor_hook()));
        self.panes.insert(id, pane)
    }

    /// Opens `pane` as a new tab of the focused stack of the main area (making one if that
    /// pane stands alone), shows and focuses it. Returns its id.
    pub(crate) fn open_in_stack(&mut self, pane: Box<dyn Pane>) -> PaneId {
        let id = self.ws.alloc_pane_id();
        self.insert_pane(id, pane);
        let tab = self.ws.active_tab_mut();
        let target = tab.focus;
        if !tab.layout.stack_onto(target, id) {
            // The focus is always in the tree; should it not be, the pane goes beside it.
            let first = tab.layout.pane_ids()[0];
            tab.layout.stack_onto(first, id);
        }
        self.focus_pane(id);
        id
    }

    fn send_subtab(&mut self, event: PaneEvent) {
        let id = self.focused_id();
        let mut ctx = Ctx::new();
        if let Some(pane) = self.panes.get_mut(&id) {
            pane.handle_event(&event, &mut ctx);
        }
        self.process_pane_requests(id, ctx.take_requests());
        self.refresh_replace_open_epochs();
    }

    pub(crate) fn process_requests(&mut self, requests: Vec<Request>) {
        self.process_requests_from(None, None, requests);
    }

    pub(crate) fn process_pane_requests(&mut self, pane_id: PaneId, requests: Vec<Request>) {
        // Don't query paths or render titles on every keystroke and background tick.
        let source = requests
            .iter()
            .any(|request| matches!(request, Request::Notify(_) | Request::Alert(_)))
            .then(|| {
                let pane = self.panes.get(&pane_id);
                let path = pane
                    .and_then(|p| p.location())
                    .map(|(path, _)| path.to_string_lossy().into_owned())
                    .filter(|path| !path.is_empty());
                let key = format!("pane:{}:{}", pane_id.0, path.as_deref().unwrap_or_default());
                let object = path.unwrap_or_else(|| pane.map(|p| p.title()).unwrap_or_default());
                let label = t!("Pane {id}: {name}", id = pane_id.0, name = object);
                let module = pane.map_or("Workspace", |p| crate::notices::pane_module(&p.kind()));
                (pane_id, key, label, module)
            });
        self.process_requests_from(Some(pane_id), source, requests);
    }

    fn process_requests_from(
        &mut self,
        origin: Option<PaneId>,
        source: Option<(PaneId, String, String, &'static str)>,
        requests: Vec<Request>,
    ) {
        for request in requests {
            match request {
                // Only the visible source pane can hand off a draft. Do not route
                // contact addresses or memo titles through command history.
                Request::Run { command, args }
                    if matches!(
                        command.as_str(),
                        "personal.open_task"
                            | "personal.open_event"
                            | "personal.sender_contact"
                            | "personal.memo_event"
                            | "personal.memo_task"
                            | "personal.contact_mail"
                            | "personal.event_source"
                            | "personal.task_source"
                    ) =>
                {
                    let (source, target) = match command.as_str() {
                        "personal.sender_contact" => ("mail", "contacts"),
                        "personal.memo_event" | "personal.open_event" => ("memo", "calendar"),
                        "personal.memo_task" | "personal.open_task" => ("memo", "todo"),
                        "personal.event_source" => ("calendar", "memo"),
                        "personal.task_source" => ("todo", "memo"),
                        _ => ("contacts", "mail"),
                    };
                    let count = if source == "memo" { 2 } else { 1 };
                    if args.len() == count
                        && origin.is_some()
                        && self.modal_pane() == origin
                        && self.addon_launcher_open(source, source)
                        && crate::addons::is_enabled(source)
                    {
                        if !crate::addons::is_enabled(target) {
                            self.notify(t!("The {addon} add-on is disabled.", addon = target));
                            continue;
                        }
                        if let (Some(addon), Some(descriptor), Some(host)) = (
                            crate::addons::id(target),
                            crate::addons::launcher(target, target),
                            Self::host_addon_launcher(target, target),
                        ) {
                            self.open_modal(host);
                            if let Err(error) = self.open_addon_main(
                                &addon,
                                &descriptor.id,
                                command.as_str(),
                                &args,
                            ) {
                                self.alert(error.to_string());
                            }
                        }
                    }
                }
                Request::Run { command, args }
                    if origin == Some(self.docks.agent)
                        && matches!(
                            command.as_str(),
                            "agent.file_candidates" | "agent.attach_candidate"
                        ) =>
                {
                    self.agent_file_candidates(args.first().map(String::as_str));
                }
                Request::Run { command, args }
                    if origin == Some(self.docks.agent)
                        && matches!(command.as_str(), "agent.enqueue" | "agent.queue_next") =>
                {
                    if let Some(id) = args.first().and_then(|s| s.parse::<u64>().ok()) {
                        self.process_agent_queue(id, command.as_str() == "agent.enqueue");
                    }
                }
                Request::Run { command, args } => self.run_command(command.as_str(), args),
                Request::Confirm(confirm) => self.ask(confirm),
                Request::Job(job) => self.add_job(job),
                Request::Notify(message) => {
                    if let Some((pane, key, label, module)) = &source {
                        self.record_notice_at(
                            message,
                            false,
                            key.clone(),
                            label.clone(),
                            module,
                            Some(*pane),
                        );
                    } else {
                        self.notify(message);
                    }
                }
                Request::Alert(message) => {
                    if let Some((pane, key, label, module)) = &source {
                        self.record_notice_at(
                            message,
                            true,
                            key.clone(),
                            label.clone(),
                            module,
                            Some(*pane),
                        );
                    } else {
                        self.alert(message);
                    }
                }
                Request::StartTransfer(request) => self.start_transfer(request),
                Request::CancelTransfer(job) => self.cancel_transfer(job),
                Request::TransferConflictReply(reply) => self.answer_transfer_conflict(reply),
                Request::OpenFile(path) => self.open_file(path),
                Request::QuarkFiles(op) => crate::quark::files::submit(op),
                Request::FileSaved(path) => {
                    self.remote_file_saved(&path);
                    self.plugin_file_saved(&path);
                }
                Request::WorkspaceFileOperation(operation) => {
                    self.start_workspace_file_operation(operation)
                }
                Request::CheckDeleteGroup { id, paths } => {
                    if let Some(refused) = self.transfer_path_refusal(&paths) {
                        self.broadcast(&PaneEvent::DeleteGroupChecked {
                            id,
                            refused: Some(refused),
                        });
                    } else {
                        self.check_delete_group(id, &paths);
                    }
                }
                Request::CheckDeleteEntry {
                    queue,
                    operation_id,
                    path,
                } => {
                    if let Some(refused) = self.transfer_path_refusal(std::slice::from_ref(&path)) {
                        self.broadcast(&PaneEvent::DeleteEntryChecked {
                            queue,
                            operation_id,
                            path,
                            refused: Some(refused),
                        });
                    } else {
                        self.check_delete_entry(queue, operation_id, path);
                    }
                }
                Request::Moved { from, to } => self.moved(from, to),
                Request::Removed(path) => self.removed(&path),
                Request::OpenAt { path, line, col } => {
                    let path = if path.is_absolute() {
                        path
                    } else {
                        self.files_root().join(path)
                    };
                    // A local file is checked here; a host's is fetched, which says so if not.
                    if self.remote.workspace.is_none() && !path.is_file() {
                        self.notify(t!("no such file: {path}", path = path.display()));
                    } else {
                        self.open_place(&path, robotou_core::LspPos::new(line, col));
                    }
                }
                Request::OpenScratch {
                    title,
                    text,
                    language,
                } => {
                    let args = vec![title, language.unwrap_or_default(), text];
                    self.show_in_editor("editor.open_scratch", args);
                }
                Request::Broadcast(event) => self.broadcast(&event),
                Request::Lsp(call) => self.request_lsp(call),
                Request::LspSync(sync) => self.lsp.sync(sync),
                Request::WorkspaceEdit(edits) => self.apply_workspace_edit(edits),
                Request::AgentSend { text } => self.send_to_agent(text, Vec::new()),
                Request::AgentSendWithReferences { text, references } => {
                    self.send_to_agent(text, references)
                }
                Request::AgentReferencePreview(reference) => {
                    self.preview_agent_reference(reference)
                }
                Request::AgentRestore { chat_id } => self.restore_agent_files(chat_id),
                Request::AgentTool {
                    chat_id,
                    call_id,
                    name,
                    input,
                    review,
                } => {
                    if self.denied_remote_tool(chat_id, &call_id, &name) {
                        self.answer_agent(
                            chat_id,
                            call_id,
                            false,
                            t!("Remote access is off. Enable it for this chat in Agent."),
                        );
                        continue;
                    }
                    if name == "run_command" {
                        self.run_reviewed_command(chat_id, call_id, &input, review);
                        continue;
                    }
                    if robotou_agent::tools::personal_review(&name) || name == "personal_list" {
                        self.personal_call(chat_id, call_id, &name, &input, review);
                        continue;
                    }
                    if matches!(
                        review,
                        Some(robotou_core::pane::AgentFileReview::Remote { .. })
                    ) {
                        self.start_remote_review(chat_id, call_id, name, input, review);
                        continue;
                    }
                    if self.remote.workspace.is_some()
                        && matches!(name.as_str(), "edit_file" | "write_file")
                        && review.is_none()
                    {
                        self.answer_agent(chat_id, call_id, false, t!("SSH review unavailable"));
                        continue;
                    }
                    if let Some(review) = review {
                        if !self.agent_review_current(&input, &review) {
                            let reason = match review {
                                robotou_core::pane::AgentFileReview::Unavailable(reason) => reason,
                                _ => t!("File changed or unavailable. Request a fresh review."),
                            };
                            self.answer_agent(chat_id, call_id, false, reason);
                            continue;
                        }
                    }
                    self.run_agent_tool(chat_id, call_id, name, input);
                }
                Request::AgentPreview {
                    chat_id,
                    call_id,
                    name,
                    input,
                } => {
                    if self.denied_remote_tool(chat_id, &call_id, &name) {
                        let why = t!("Remote access is off. Enable it for this chat in Agent.");
                        self.broadcast(&PaneEvent::AgentPreview {
                            review: Some(robotou_core::pane::AgentFileReview::Unavailable(
                                why.clone(),
                            )),
                            chat_id,
                            call_id,
                            lines: vec![why],
                        });
                        continue;
                    }
                    if self.remote.workspace.is_some()
                        && matches!(name.as_str(), "edit_file" | "write_file")
                    {
                        self.start_remote_review(chat_id, call_id, name, input, None);
                        continue;
                    }
                    if name == "run_command" {
                        self.ensure_agent_command_link(chat_id);
                    }
                    let (lines, review) = if name == "run_command" {
                        self.command_review(chat_id, &input)
                    } else {
                        self.agent_preview(&name, &input)
                    };
                    self.broadcast(&PaneEvent::AgentPreview {
                        review,
                        chat_id,
                        call_id: call_id.clone(),
                        lines,
                    });
                    self.check_auto_approval(chat_id, &call_id);
                }
            }
        }
        self.sync_remote_copy_operations();
        self.flush_remote_uploads();
    }

    /// Runs a command; a failure becomes the status message.
    pub fn run_command(&mut self, id: &str, args: Vec<String>) {
        if let Err(err) = self.execute(id, args) {
            self.alert(err.to_string());
        }
    }

    /// Opens a file in the code tab: switches to that tab, puts the file into the editor that
    /// had focus last (or the first editor there) and focuses it. Relative paths are taken
    /// from the files root.
    pub fn open_file(&mut self, path: PathBuf) {
        if let Some(path) = path
            .to_str()
            .filter(|s| s.starts_with(crate::quark::files::PREFIX))
        {
            if !crate::addons::is_enabled("quark") {
                self.notify(t!("Quark Drive is disabled."));
            } else if !matches!(&self.mode, Mode::Quark(state) if state.restoring()) {
                self.mode = Mode::Quark(Box::new(crate::quark::Picker::path(path.to_owned())));
            }
            return;
        }
        let path = if path.is_absolute() {
            path
        } else {
            self.files_root().join(path)
        };
        if self.replace_writes_path(&path) {
            self.notify(t!(
                "that file is being replaced; open it when applying finishes"
            ));
            return;
        }
        if self.remote.workspace.is_some() && database_name(&path) && self.fetch_remote_file(&path)
        {
            return;
        }
        if is_sqlite(&path) {
            let arg = path.to_string_lossy().into_owned();
            // On a host the database is fetched first, which `sql connect` does; here it
            // opens in a console of its own.
            let command = if self.remote.workspace.is_some() {
                "sql.connect"
            } else {
                "sql.open_console"
            };
            if let Err(err) = self.execute(command, vec![arg]) {
                self.notify(format!("{err:#}"));
            }
            return;
        }
        if Self::desktop_document(&path) {
            if let Err(message) = self.preview_document(path) {
                self.notify(message);
            }
            return;
        }
        if crate::preview::previews_on_open(&path) {
            if let Err(message) = self.preview_file_command(&[path.to_string_lossy().into_owned()])
            {
                self.notify(message);
            }
            return;
        }
        if self.fetch_remote_file(&path) {
            return;
        }
        let arg = path.to_string_lossy().into_owned();
        self.show_in_editor("editor.open_path", vec![arg]);
    }

    /// The first of `args`, a file, by its own name when it is a remote workspace's copy.
    fn name_as_copy(&self, args: &mut [String]) {
        if let Some(arg) = args.first_mut() {
            let path = self.files_root().join(&*arg);
            if let Some(path) = self.remote_copy_path(&path) {
                *arg = path.to_string_lossy().into_owned();
            }
        }
    }

    /// Shows the code tab, focuses the editor that takes files and runs the editor command
    /// `command` with `args` in it (`editor.open_path` or `editor.open_scratch`).
    pub(crate) fn show_in_editor(&mut self, command: &str, mut args: Vec<String>) {
        let opens_file = matches!(
            command,
            "editor.open_path" | "editor.open_at" | "editor.open_remote_copy"
        );
        if opens_file {
            self.name_as_copy(&mut args);
        }
        if opens_file
            && args.first().is_some_and(|arg| {
                let path = PathBuf::from(arg);
                let path = if path.is_absolute() {
                    path
                } else {
                    self.files_root().join(path)
                };
                self.replace_writes_path(&path)
            })
        {
            self.notify(t!(
                "that file is being replaced; open it when applying finishes"
            ));
            return;
        }
        if !self.allow_leave_focused() {
            return;
        }
        if !self.ws.select_tab_named("code") {
            self.notify(t!("no code tab to open the file in"));
            return;
        }
        self.after_tab_change();
        let target = match self.editor_target() {
            Some(id) => id,
            None => {
                self.focus = Focus::Center;
                if let Err(err) = self.split_focused(SplitDir::Right) {
                    self.notify(err.to_string());
                    return;
                }
                self.ws.active_tab().focus
            }
        };
        self.focus_pane(target);
        let opened = args.first().map(PathBuf::from);
        let mut ctx = Ctx::new();
        if let Some(pane) = self.panes.get_mut(&target) {
            pane.run_command(command, &args, &mut ctx);
        }
        self.process_pane_requests(target, ctx.take_requests());
        self.refresh_replace_open_epochs();
        if let Some(path) =
            opened.filter(|_| matches!(command, "editor.open_path" | "editor.open_at"))
        {
            self.replay_diagnostics(target, &path);
        }
    }

    /// Delivers an event to every pane, the ones that send it included.
    pub(crate) fn broadcast(&mut self, event: &PaneEvent) {
        let mut pane_requests = Vec::new();
        for (id, pane) in &mut self.panes {
            let mut ctx = Ctx::new();
            pane.handle_event(event, &mut ctx);
            pane_requests.push((*id, ctx.take_requests()));
        }
        for (id, requests) in pane_requests {
            self.process_pane_requests(id, requests);
        }
    }

    /// The editor in the code tab that should receive files and commands: the one that had
    /// focus last, else the first editor of that tab.
    pub(crate) fn editor_target(&self) -> Option<PaneId> {
        let index = self.ws.tabs.iter().position(|t| t.name == "code")?;
        let ids = self.ws.tabs[index].layout.pane_ids();
        if let Some(last) = self.last_editor.filter(|id| ids.contains(id)) {
            return Some(last);
        }
        ids.into_iter().find(|id| {
            self.panes
                .get(id)
                .is_some_and(|p| p.kind() == PaneKind::Editor)
        })
    }

    /// Root of the files tree. Falls back to saved state for other panes, then the
    /// working directory.
    pub fn files_root(&self) -> PathBuf {
        if let Some(files) = self.panes.get(&self.docks.files).and_then(|pane| {
            (pane.as_ref() as &dyn std::any::Any).downcast_ref::<robotou_files::FilesPane>()
        }) {
            return files.root().to_owned();
        }
        self.panes
            .get(&self.docks.files)
            .and_then(|p| {
                p.save_state()
                    .get("root")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    fn transfer_path_refusal(&self, paths: &[PathBuf]) -> Option<String> {
        paths
            .iter()
            .any(|path| self.transfer_reserves_local_path(path))
            .then(|| t!("wait for the transfer to finish"))
    }

    fn relocation_paths(&self, id: &str, args: &[String]) -> Option<Vec<PathBuf>> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        let at = words
            .iter()
            .position(|word| *word == "--to" || *word == "--into")?;
        let from = robotou_core::workspace_fs::RelPath::parse(&words[..at].join(" ")).ok()?;
        if from.as_str().is_empty() {
            return None;
        }
        let root = self.files_root();
        let source = from.to_local(&root);
        let rest = words[at + 1..].join(" ");
        let target = if id == "files.rename" {
            if rest.trim().is_empty() || rest.contains('/') {
                return None;
            }
            source.parent()?.join(rest.trim())
        } else {
            let into = if rest.trim().is_empty() || rest.trim() == "." {
                root
            } else {
                robotou_core::workspace_fs::RelPath::parse(rest.trim())
                    .ok()?
                    .to_local(&root)
            };
            into.join(source.file_name()?)
        };
        Some(vec![source, target])
    }

    fn marked_move_paths(&self, args: &[String]) -> Option<Vec<PathBuf>> {
        let state = self.panes.get(&self.docks.files)?.save_state();
        let root = state.get("root")?.as_str().map(PathBuf::from)?;
        let text = args.join(" ");
        let into = if text.trim().is_empty() || text.trim() == "." {
            root
        } else {
            robotou_core::workspace_fs::RelPath::parse(text.trim())
                .ok()?
                .to_local(&root)
        };
        let mut paths = Vec::new();
        for source in state.get("marked")?.as_array()? {
            let source = PathBuf::from(source.as_str()?);
            paths.push(source.clone());
            paths.push(into.join(source.file_name()?));
        }
        (!paths.is_empty()).then_some(paths)
    }

    fn start_workspace_file_operation(&mut self, operation: WorkspaceFileOperation) {
        let (queued, paths) = match &operation {
            WorkspaceFileOperation::Queued {
                queue,
                operation_id,
                operation,
            } => {
                let (path, paths) = match operation.as_ref() {
                    WorkspaceFileOperation::Move { from, to } => {
                        (Some(from.clone()), vec![from.clone(), to.clone()])
                    }
                    WorkspaceFileOperation::Delete(path) => {
                        (Some(path.clone()), vec![path.clone()])
                    }
                    _ => (None, Vec::new()),
                };
                (path.map(|path| (*queue, *operation_id, path)), paths)
            }
            WorkspaceFileOperation::Move { from, to } => (None, vec![from.clone(), to.clone()]),
            WorkspaceFileOperation::Delete(path) => (None, vec![path.clone()]),
            _ => (None, Vec::new()),
        };
        let Some(message) = self.transfer_path_refusal(&paths) else {
            self.remote_workspace_file_operation(operation);
            return;
        };
        if let Some((queue, operation_id, path)) = queued {
            self.broadcast(&PaneEvent::WorkspaceFileOperationFinished {
                queue,
                operation_id,
                path,
                error: Some(message),
            });
        } else {
            self.notify(message);
        }
    }

    /// Names of unsaved buffers in every pane, sorted.
    pub(crate) fn unsaved_files(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .panes
            .values()
            .flat_map(|p| p.unsaved_files())
            .collect();
        names.sort();
        names
    }

    /// Typed paths of dirty file-backed buffers in every pane.
    pub(crate) fn unsaved_paths(&self) -> Vec<PathBuf> {
        self.panes
            .values()
            .flat_map(|pane| pane.unsaved_paths())
            .collect()
    }

    /// Offers a command the app does not know to the focused pane, then to the code tab's
    /// editor. Returns true when a pane handled it.
    pub(crate) fn offer_to_panes(&mut self, id: &str, args: &[String]) -> bool {
        let mut targets = vec![self.focused_id()];
        targets.extend(self.editor_target());
        // The files panel's commands work from anywhere (the palette, the View menu), shown
        // or not.
        if id.starts_with("files.") {
            targets.push(self.docks.files);
        }
        for target in targets {
            if matches!(id, "editor.save" | "editor.overwrite")
                && self
                    .panes
                    .get(&target)
                    .and_then(|pane| pane.active_file())
                    .is_some_and(|(path, _)| self.transfer_reserves_local_path(&path))
            {
                self.notify(t!("wait for the transfer to finish"));
                return true;
            }
            let mut ctx = Ctx::new();
            let handled = self
                .panes
                .get_mut(&target)
                .is_some_and(|pane| pane.run_command(id, args, &mut ctx));
            self.process_pane_requests(target, ctx.take_requests());
            if handled {
                self.refresh_replace_open_epochs();
                return true;
            }
        }
        self.refresh_replace_open_epochs();
        false
    }

    /// A configuration draft may require save/discard before leaving it. Shared by keyboard,
    /// command and mouse navigation so mouse clicks cannot bypass the dirty-state prompt.
    pub(crate) fn allow_leave_focused(&mut self) -> bool {
        let id = self.focused_id();
        let mut ctx = Ctx::new();
        let allowed = self
            .panes
            .get_mut(&id)
            .is_none_or(|p| p.request_leave(&mut ctx));
        self.process_pane_requests(id, ctx.take_requests());
        if !allowed {
            self.changed = true;
        }
        allowed
    }

    fn run_settings_command(&mut self, id: &str, args: Vec<String>) -> anyhow::Result<()> {
        self.open_modal(Launcher::Settings);
        let pane_id = self.focused_id();
        let mut ctx = Ctx::new();
        let handled = self
            .panes
            .get_mut(&pane_id)
            .is_some_and(|p| p.run_command(id, &args, &mut ctx));
        self.process_pane_requests(pane_id, ctx.take_requests());
        if !handled {
            bail!(t!("unknown command: {id}", id));
        }
        Ok(())
    }

    /// SQL commands go to the focused console or db panel of the DB box; from elsewhere to the
    /// box's console used last (else its first), which gets focus.
    pub(crate) fn run_sql_command(&mut self, id: &str, args: Vec<String>) -> anyhow::Result<()> {
        let focused = self.focused_id();
        if self.box_of(focused) == Some(Launcher::Db) && self.focus == Focus::Modal {
            return self.run_on_sql_pane(focused, id, args);
        }
        let pane_id = self.db_console();
        self.focus_pane(pane_id);
        self.run_on_sql_pane(pane_id, id, args)
    }

    /// The DB box's console to send SQL to: the one used last, else the one it shows, else its
    /// first (the box always has one).
    fn db_console(&mut self) -> PaneId {
        let panel = self.docks.db;
        let box_ids = self.ensure_box(Launcher::Db).pane_ids();
        let consoles: Vec<PaneId> = box_ids
            .into_iter()
            .filter(|id| {
                self.panes
                    .get(id)
                    .is_some_and(|pane| pane.kind() == PaneKind::Sql)
            })
            .collect();
        let shown = self.boxes.get(&Launcher::Db).map(|area| area.focus);
        [self.last_sql, shown]
            .into_iter()
            .flatten()
            .find(|id| consoles.contains(id))
            .or(consoles.first().copied())
            .unwrap_or(panel)
    }

    /// Opens `pane` as a console tab of the DB box and focuses it. A blank console nobody typed
    /// into gives it its place.
    fn open_in_db_box(&mut self, pane: Box<dyn Pane>) -> anyhow::Result<PaneId> {
        let target = self.db_console();
        let id = self.ws.alloc_pane_id();
        self.panes.insert(id, pane);
        let panel = self.docks.db;
        let area = self.ensure_box(Launcher::Db);
        let placed = if target != panel && area.layout.contains(target) {
            area.layout.stack_onto(target, id)
        } else {
            area.insert_beside(panel, id, 0.3)
        };
        if !placed {
            self.panes.remove(&id);
            bail!(t!("cannot place SQL console in the DB box"));
        }
        let blank = self.panes.get(&target).is_some_and(|p| {
            let state = p.save_state();
            p.kind() == PaneKind::Sql
                && state["path"].is_null()
                && state["draft"].as_str().is_none_or(|d| d.trim().is_empty())
        });
        if blank && target != id {
            let removed = self
                .boxes
                .get_mut(&Launcher::Db)
                .is_some_and(|area| area.layout.remove(target));
            if removed {
                self.panes.remove(&target);
                self.retire_preserved_session_record(target);
            }
        }
        let remote = self.remote.workspace.is_some();
        self.tell_sql_panes(remote);
        self.focus_pane(id);
        Ok(id)
    }

    fn run_on_sql_pane(
        &mut self,
        pane_id: PaneId,
        id: &str,
        args: Vec<String>,
    ) -> anyhow::Result<()> {
        let mut ctx = Ctx::new();
        let handled = self
            .panes
            .get_mut(&pane_id)
            .is_some_and(|p| p.run_command(id, &args, &mut ctx));
        self.process_pane_requests(pane_id, ctx.take_requests());
        if !handled {
            bail!(t!("unknown command: {id}", id));
        }
        Ok(())
    }

    /// `sql.open_console <path> [table]` (`--new`: the new connection form): a console as a tab
    /// of the DB box, from the db panel.
    fn open_sql_console(&mut self, args: &[String]) -> anyhow::Result<()> {
        let mut resolved = args.to_vec();
        if let Some(path) = resolved.first_mut().filter(|path| *path != "--new") {
            if self.remote.workspace.is_none() {
                *path = self
                    .files_root()
                    .join(robotou_core::cmdline::expand_home(path))
                    .to_string_lossy()
                    .into_owned();
            }
        }
        let args = resolved.as_slice();
        // Reopening the same file or table keeps the existing draft.
        if let [path, ..] = args {
            let table = args
                .get(1)
                .map(String::as_str)
                .unwrap_or_else(|| robotou_core::i18n::tr("console"));
            let name = std::path::Path::new(path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());
            let console = format!("{name}: {table}");
            let found = self.boxes.get(&Launcher::Db).and_then(|area| {
                area.pane_ids().into_iter().find(|id| {
                    self.panes.get(id).is_some_and(|p| {
                        let state = p.save_state();
                        p.kind() == PaneKind::Sql
                            && (p.as_ref() as &dyn std::any::Any)
                                .downcast_ref::<crate::panes::sql::SqlPane>()
                                .is_some_and(|pane| pane.is_open())
                            && state["console"] == console.as_str()
                            && state["path"] == path.as_str()
                    })
                })
            });
            if let Some(id) = found {
                self.focus_pane(id);
                return Ok(());
            }
        }
        let pane = match args {
            [flag] if flag == "--new" => crate::panes::sql::SqlPane::console_with_wizard(),
            [path] => crate::panes::sql::SqlPane::console(PathBuf::from(path), None),
            [path, table] => crate::panes::sql::SqlPane::console(PathBuf::from(path), Some(table)),
            _ => bail!(t!("usage: sql open_console <path> [table]")),
        };
        self.open_in_db_box(Box::new(pane))?;
        Ok(())
    }

    /// Opens an add-on's single main view beside its launcher panel and sends it a command.
    fn open_addon_main(
        &mut self,
        addon: &robotou_addon_api::AddonId,
        launcher_id: &robotou_addon_api::LauncherId,
        command: &str,
        args: &[String],
    ) -> anyhow::Result<()> {
        let title = crate::addons::registry()
            .lock()
            .ok()
            .and_then(|registry| registry.descriptor(addon).map(|item| item.title))
            .unwrap_or(addon.as_str());
        if !crate::addons::is_enabled(addon.as_str()) {
            let title = robotou_core::i18n::tr(title);
            bail!(t!("The {addon} add-on is disabled.", addon = title));
        }
        let descriptor = crate::addons::launcher(addon.as_str(), launcher_id.as_str())
            .context(t!("Add-on unavailable: {addon}", addon = title))?;
        let host = Self::host_addon_launcher(addon.as_str(), launcher_id.as_str())
            .context(t!("Add-on unavailable: {addon}", addon = title))?;
        let panel_kind = PaneKind::Addon {
            addon: addon.clone(),
            view: descriptor.layout.panel.clone(),
        };
        let panel = self
            .panes
            .iter()
            .find_map(|(id, pane)| {
                (crate::addons::canonical_kind(pane.kind()) == panel_kind).then_some(*id)
            })
            .context(t!("Add-on unavailable: {addon}", addon = title))?;
        let main_kind = PaneKind::Addon {
            addon: addon.clone(),
            view: descriptor.layout.main,
        };
        let found = self.ensure_box(host).pane_ids().into_iter().find(|id| {
            self.panes
                .get(id)
                .is_some_and(|pane| crate::addons::canonical_kind(pane.kind()) == main_kind)
        });
        let pane = match found.filter(|pane| self.panes.contains_key(pane)) {
            Some(pane) => pane,
            None => {
                let pane = self.ws.alloc_pane_id();
                self.panes.insert(pane, make_pane(&main_kind, &Value::Null));
                if !self.ensure_box(host).insert_beside(
                    panel,
                    pane,
                    if host == Launcher::Mail {
                        BoxArea::MAIL_PANEL_RATIO
                    } else {
                        0.3
                    },
                ) {
                    self.panes.remove(&pane);
                    bail!(t!("cannot place add-on pane in its box"));
                }
                pane
            }
        };
        self.focus_pane(pane);
        let mut ctx = Ctx::new();
        if let Some(pane) = self.panes.get_mut(&pane) {
            pane.run_command(command, args, &mut ctx);
        }
        self.process_pane_requests(pane, ctx.take_requests());
        Ok(())
    }

    fn run_addon_command(
        &mut self,
        addon: robotou_addon_api::AddonId,
        descriptor: robotou_addon_api::CommandDescriptor,
        args: Vec<String>,
    ) -> anyhow::Result<()> {
        use robotou_addon_api::CommandTarget;
        if (descriptor.validator.is_some() || descriptor.target == CommandTarget::Overlay)
            && !crate::addons::is_enabled(addon.as_str())
        {
            let title = crate::addons::registry()
                .lock()
                .ok()
                .and_then(|registry| registry.descriptor(&addon).map(|item| item.title))
                .unwrap_or(addon.as_str());
            let title = robotou_core::i18n::tr(title);
            bail!(t!("The {addon} add-on is disabled.", addon = title));
        }
        if let Some(validate) = &descriptor.validator {
            #[cfg(all(test, feature = "mail"))]
            ADDON_VALIDATOR_INVOCATIONS.with(|count| count.set(count.get() + 1));
            validate(&args).map_err(anyhow::Error::msg)?;
        }
        match descriptor.target {
            CommandTarget::Overlay => {
                if addon.as_str() != "quark" || descriptor.id != "drive.quark" {
                    bail!(t!("Not available now"));
                }
                if !args.is_empty() {
                    bail!(t!("Usage: quark"));
                }
                self.overlay_scrollbar_content.changed();
                self.mode = Mode::Quark(Box::new(crate::quark::Picker::open(
                    self.quark_mount.as_ref(),
                )));
            }
            CommandTarget::NewItem { launcher } => {
                if !args.is_empty() {
                    bail!(t!("Not available now"));
                }
                self.launch_addon(
                    addon.as_str(),
                    launcher.as_str(),
                    false,
                    Some(descriptor.id),
                )?;
            }
            CommandTarget::Launcher {
                launcher,
                web_first,
                toggle,
            } => {
                if toggle {
                    self.toggle_addon_launcher(addon.as_str(), launcher.as_str());
                } else if web_first {
                    self.activate_addon_launcher(addon.as_str(), launcher.as_str(), false)?;
                } else if crate::addons::is_enabled(addon.as_str()) {
                    let host = Self::host_addon_launcher(addon.as_str(), launcher.as_str())
                        .context(t!("Add-on unavailable: {addon}", addon))?;
                    self.open_modal(host);
                } else {
                    self.activate_addon_launcher(addon.as_str(), launcher.as_str(), false)?;
                }
            }
            CommandTarget::PanelAction { launcher } => {
                let owner = crate::addons::launcher(addon.as_str(), launcher.as_str())
                    .context(t!("Not available now"))?;
                let available = self.focus == Focus::Modal
                    && crate::addons::is_enabled(addon.as_str())
                    && self.addon_launcher_open(addon.as_str(), launcher.as_str())
                    && self.panes.get(&self.focused_id()).is_some_and(|pane| {
                        pane.context_menu()
                            .iter()
                            .any(|item| item.command.as_str() == descriptor.id)
                    });
                if !available {
                    bail!(t!("Not available now"));
                }
                self.run_addon_panel_command(
                    addon.as_str(),
                    &owner.layout.panel,
                    descriptor.id,
                    &args,
                );
            }
            CommandTarget::MainView { launcher, command } => {
                self.open_addon_main(&addon, &launcher, command, &args)?;
            }
            CommandTarget::AllViews => {
                let ids: Vec<PaneId> = self
                    .panes
                    .iter()
                    .filter_map(
                        |(id, pane)| match crate::addons::canonical_kind(pane.kind()) {
                            PaneKind::Addon {
                                addon: pane_addon, ..
                            } if pane_addon == addon => Some(*id),
                            _ => None,
                        },
                    )
                    .collect();
                for id in ids {
                    let mut ctx = Ctx::new();
                    if let Some(pane) = self.panes.get_mut(&id) {
                        pane.run_command(descriptor.id, &args, &mut ctx);
                    }
                    self.process_pane_requests(id, ctx.take_requests());
                }
            }
            CommandTarget::NoticeAndClose { message } => {
                self.notify(robotou_core::i18n::tr(message));
                self.close_modal();
            }
        }
        Ok(())
    }

    /// The browser pane, created (and configured from `[browser]`) the first time it is needed.
    /// It is placed in the code tab only when it is shown ([`App::show_browser`]): pages the agent
    /// reads go to it in the background.
    pub(crate) fn browser_pane_id(&mut self) -> PaneId {
        let mut found: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, pane)| pane.kind() == PaneKind::Browser)
            .map(|(id, _)| *id)
            .collect();
        found.sort();
        // One the tabs show comes first.
        if let Some(id) = found
            .iter()
            .copied()
            .find(|id| self.ws.tabs.iter().any(|tab| tab.layout.contains(*id)))
            .or(found.first().copied())
        {
            return id;
        }
        let id = self.ws.alloc_pane_id();
        let mut pane = make_pane(&PaneKind::Browser, &Value::Null);
        let config = [self.browser_config.clone()];
        pane.run_command("browser.configure", &config, &mut Ctx::new());
        self.panes.insert(id, pane);
        id
    }

    /// Shows the browser pane `id`: where a tab has it, or else as the next pane of the code
    /// tab's stack.
    fn show_browser(&mut self, id: PaneId) -> anyhow::Result<()> {
        if let Some(tab) = self.ws.tabs.iter().position(|tab| tab.layout.contains(id)) {
            if tab != self.ws.active {
                self.ws.active = tab;
                self.after_tab_change();
            }
        } else {
            if !self.ws.select_tab_named("code") {
                bail!(t!("no code tab to open the file in"));
            }
            self.after_tab_change();
            let tab = self.ws.active_tab_mut();
            let target = tab.focus;
            if !tab.layout.stack_onto(target, id) {
                let first = tab.layout.pane_ids()[0];
                tab.layout.stack_onto(first, id);
            }
        }
        self.focus_pane(id);
        Ok(())
    }

    /// Runs a `browser.*` command on the browser pane. Every command but `configure` shows the
    /// pane and focuses it first.
    fn run_browser_command(&mut self, id: &str, args: Vec<String>) -> anyhow::Result<()> {
        if id == "browser.configure" {
            self.browser_config = args.first().cloned().unwrap_or_default();
        }
        let pane_id = self.browser_pane_id();
        if id != "browser.configure" {
            self.show_browser(pane_id)?;
        }
        let mut ctx = Ctx::new();
        let handled = self
            .panes
            .get_mut(&pane_id)
            .is_some_and(|pane| pane.run_command(id, &args, &mut ctx));
        self.process_pane_requests(pane_id, ctx.take_requests());
        if !handled {
            bail!(t!("unknown command: {id}", id));
        }
        Ok(())
    }

    /// Runs a `term.*` command on the terminal dock, whether or not it has focus. Starting a
    /// terminal or a command also shows and focuses the dock so the output can be seen.
    fn run_terminal_command(&mut self, id: &str, args: Vec<String>) -> anyhow::Result<()> {
        if id == "term.run" {
            if args.is_empty() {
                bail!(t!("usage: term run <command>"));
            }
            if self.remote.workspace.is_some() {
                return self.remote_run(&args.join(" "));
            }
        }
        if matches!(id, "term.run" | "term.new") {
            DockKind::Terminal.set_visible(self.ws.active_tab_mut(), true);
            self.focus = Focus::Dock(DockKind::Terminal);
        }
        self.sync_terminal_size();
        let target = self.docks.terminal;
        let mut ctx = Ctx::new();
        let handled = self
            .panes
            .get_mut(&target)
            .is_some_and(|pane| pane.run_command(id, &args, &mut ctx));
        self.process_pane_requests(target, ctx.take_requests());
        if !handled {
            bail!(t!("unknown command: {id}", id));
        }
        Ok(())
    }

    /// Runs a `git.*` command on the git dock, whether or not it has focus.
    pub(crate) fn run_git_command(&mut self, id: &str, args: Vec<String>) -> anyhow::Result<()> {
        let target = self.docks.git;
        let mut ctx = Ctx::new();
        let handled = self
            .panes
            .get_mut(&target)
            .is_some_and(|pane| pane.run_command(id, &args, &mut ctx));
        self.process_pane_requests(target, ctx.take_requests());
        if !handled {
            bail!(t!("unknown command: {id}", id));
        }
        Ok(())
    }

    /// Opens the palette on a command line: `>` and `args` joined (a leading slash is dropped).
    pub(crate) fn prefill_cmdline(&mut self, args: &[String]) {
        let line = args.join(" ");
        let line = line.strip_prefix('/').unwrap_or(&line);
        // The focused pane's own commands are shown without its name, as they can be typed.
        let line = self
            .focused_kind()
            .scope()
            .and_then(|scope| line.strip_prefix(scope)?.strip_prefix(' '))
            .unwrap_or(line);
        // Values at once, e.g. the folders of `workspace open ~/`.
        self.open_palette(&format!(">{line}"));
    }

    /// Says once that the local server had to run on a thread of robotou, and `why`.
    pub(crate) fn tell_on_a_thread(&mut self, why: Option<&str>) -> bool {
        let Some(why) = why.filter(|_| !self.told_on_a_thread) else {
            return false;
        };
        self.told_on_a_thread = true;
        self.notify(t!(
            "terminals and jobs end with robotou: its server cannot run apart here ({why})",
            why
        ));
        true
    }

    /// The project files, listed on a worker thread: of the remote workspace when one is open.
    pub(crate) fn project_listing(&self) -> FileListing {
        let files = self.listed_files();
        FileListing::loading(move || robotou_files::project_files(&*files, PROJECT_FILE_CAP))
    }

    /// Runs the command `id` with its arguments.
    pub fn execute(&mut self, id: &str, args: Vec<String>) -> anyhow::Result<()> {
        let outer = !self.handling_input;
        if outer {
            self.begin_input(true, true);
        }
        let result = self.execute_inner(id, args);
        if outer {
            self.finish_input();
        }
        result
    }

    fn execute_inner(&mut self, id: &str, mut args: Vec<String>) -> anyhow::Result<()> {
        if id == "settings.agent_from_mail" {
            if matches!(self.mode, Mode::Normal)
                && (self.modal.is_none() || self.focused_kind().scope() == Some("mail"))
            {
                self.run_settings_command("settings.agent", Vec::new())?;
            } else {
                self.notify(t!("Open Agent settings from Actions."));
            }
            return Ok(());
        }
        if id == "sync.offer_calendar" {
            // Browser sign-in can finish while the user is working in another pane.
            if matches!(self.mode, Mode::Normal) && self.focused_kind().scope() == Some("mail") {
                self.ask(robotou_core::Confirm {
                    title: t!("Set up Outlook Calendar sync?"),
                    message: t!("Mail is connected. Calendar needs separate Microsoft permission. Check the account and choose what to sync."),
                    items: Vec::new(),
                    yes: t!("Set up sync"),
                    command: "sync.calendar_setup".into(),
                    args: Vec::new(),
                });
            } else {
                self.notify(t!("Mail is connected. Open Calendar → More → Sync options to set up Outlook sync."));
            }
            return Ok(());
        }
        if self.desk.secondary && !self.desk.away() && crate::desk::main_window_only(id) {
            bail!(t!("Switch workspaces in the main window"));
        }
        if matches!(
            id,
            "editor.open_path" | "editor.open_at" | "editor.open_remote_copy"
        ) {
            self.name_as_copy(&mut args);
        }
        let addon_in_place = crate::addons::command(id).is_some_and(|(_, command)| {
            matches!(
                command.target,
                robotou_addon_api::CommandTarget::AllViews
                    | robotou_addon_api::CommandTarget::PanelAction { .. }
                    | robotou_addon_api::CommandTarget::NoticeAndClose { .. }
            )
        });
        let in_place = id.starts_with("settings.")
            || id.starts_with("debug.")
            || id.starts_with("notebook.")
            || id.starts_with("sessions.")
            || id.starts_with("preview.")
            || addon_in_place
            || id.starts_with("session.")
            || id == "workspace.prune"
            || (id.starts_with("editor.") && id != "editor.open")
            || matches!(
                id,
                "cmdline.prefill"
                    | "screen.capture"
                    | "screen.otp_clipboard"
                    | "screen.otp_file"
                    | "menu.bar"
                    | "cmdline.open"
                    | "palette.open"
                    | "menu.open"
                    | "context.open"
                    | "pane.send_esc"
                    | "project.replace_apply"
                    | "session.save"
                    | "remote.open"
                    | "remote.close"
                    | "remote.terminal"
                    | "remote.terminal_new"
                    | "workspace.pick"
                    | "changes.show"
                    | "workspace.open_prompt"
                    | "workspace.open_local_prompt"
                    | "file.open_prompt"
                    | "menu.main"
                    | "panel.hide_terminal"
                    | "remote.layout_history"
                    | "remote.layout_pick"
                    | "remote.layout_save"
                    | "remote.layout_restore"
                    | "remote.push"
                    | "remote.overwrite"
                    | "remote.revert"
                    | "files.changed"
                    | "remote.diff"
                    | "remote.forward"
                    | "remote.ports"
                    | "drive.quark"
                    | "remote.usb"
                    | "remote.usb.list"
                    | "remote.unforward"
                    | "remote.forwards"
                    | "ssh.connect"
                    | "ssh.disconnect"
                    | "ssh.status"
                    | "ssh.route"
                    | "ssh.redial"
                    | "subtab.prev"
                    | "subtab.next"
                    | "stack.prev"
                    | "stack.next"
                    | "subtab.new"
                    | "subtab.close"
                    | "ui.reload_status_metrics"
            );
        if !in_place && !self.allow_leave_focused() {
            return Ok(());
        }
        if let Some((addon, command)) = crate::addons::command(id) {
            return self.run_addon_command(addon, command, args);
        }
        if let Some((addon, launcher)) =
            crate::addons::descriptors()
                .into_iter()
                .find_map(|descriptor| {
                    descriptor
                        .launchers
                        .into_iter()
                        .find(|launcher| launcher.command == id)
                        .map(|launcher| (descriptor.id, launcher))
                })
        {
            return self.activate_addon_launcher(addon.as_str(), launcher.id.as_str(), false);
        }
        if let Some((addon, launcher)) = crate::addons::unavailable_command(id) {
            return self.activate_addon_launcher(addon, launcher, false);
        }
        // All explicit preview routes share the same database detection as Enter.
        // Mail rich preview without a path belongs to the open message.
        if matches!(
            id,
            "file.preview"
                | "file.preview_image"
                | "file.preview_rich"
                | "file.preview_window"
                | "file.preview_web"
        ) && !(args.is_empty() && self.modal == Some(Launcher::Mail))
        {
            if let Ok((path, _)) = self.selected_preview_path(&args) {
                if database_name(&path) && self.fetch_for_view(&path, true) {
                    return Ok(());
                }
                if is_sqlite(&path) {
                    self.open_file(path);
                    return Ok(());
                }
            }
        }
        match id {
            "tab.next" => self.switch_tab(|ws| ws.next_tab()),
            "tab.prev" => self.switch_tab(|ws| ws.prev_tab()),
            "tab.goto" => {
                let name = args.first().context(t!("usage: tab <name>"))?;
                if self.ws.select_tab_named(name) {
                    self.after_tab_change();
                } else {
                    // The SQL and mail tabs became panels: `tab sql` and `tab mail` show them.
                    // OTP and settings open their boxes.
                    match name.to_ascii_lowercase().as_str() {
                        "sql" | "db" => self.open_modal(Launcher::Db),
                        alias if crate::addons::launcher_for_alias(alias).is_some() => {
                            let (addon, launcher) = crate::addons::launcher_for_alias(alias)
                                .expect("checked registered launcher alias");
                            self.activate_addon_launcher(
                                addon.as_str(),
                                launcher.id.as_str(),
                                false,
                            )?;
                        }
                        alias if crate::addons::unavailable_alias(alias).is_some() => {
                            let (addon, launcher) = crate::addons::unavailable_alias(alias)
                                .expect("checked compatibility alias");
                            self.activate_addon_launcher(addon, launcher, false)?;
                        }
                        "settings" => self.open_modal(Launcher::Settings),
                        _ => bail!(t!("no tab named {name}", name)),
                    }
                }
            }
            "pane.focus" => {
                let text = args.first().context(t!("usage: pane.focus <number>"))?;
                let number: usize = text.parse().context(t!("pane number must be a number"))?;
                let id = *self
                    .numbered_panes()
                    .get(number.wrapping_sub(1))
                    .context(t!("no pane with that number"))?;
                self.focus_pane(id);
            }
            "focus.left" => self.move_focus(Direction::Left),
            "focus.right" => self.move_focus(Direction::Right),
            "focus.up" => self.move_focus(Direction::Up),
            "focus.down" => self.move_focus(Direction::Down),
            "pane.split_right" => self.split_focused(SplitDir::Right)?,
            "pane.split_down" => self.split_focused(SplitDir::Down)?,
            "pane.close" => {
                let confirmed = robotou_core::take_confirmed(&mut args);
                self.close_focused(confirmed)?
            }
            "pane.resize" if args.is_empty() => self.open_resize_menu()?,
            "pane.resize" => {
                let dir = parse_direction(args.first().map(String::as_str))?;
                self.resize_focused(dir)?;
            }
            "pane.zoom" => self.zoomed = !self.zoomed,
            "panel.toggle_files" => self.toggle_dock(DockKind::Files),
            "panel.toggle_git" => self.toggle_dock(DockKind::Git),
            "panel.toggle_db" => self.toggle_modal(Launcher::Db),
            "panel.toggle_terminal" => self.toggle_dock(DockKind::Terminal),
            // The terminal panel's last session was closed.
            "panel.hide_terminal" => {
                DockKind::Terminal.set_visible(self.ws.active_tab_mut(), false);
                if self.focus == Focus::Dock(DockKind::Terminal) {
                    self.focus = Focus::Center;
                    self.normalize_focus();
                }
                self.notify_terminal_assistance_focus();
            }
            "panel.toggle_agent" => self.toggle_dock(DockKind::Agent),
            "agent.add_files" => self.add_files_to_agent_draft()?,
            "agent.add_diff" => self.add_diff_to_agent_draft()?,
            "agent.add_selection" => self.add_selection_to_agent_draft()?,
            "panel.hide_all" => self.hide_all_docks(),
            "subtab.prev" => self.step_subtab(-1),
            "subtab.next" => self.step_subtab(1),
            "stack.prev" => self.step_stack(-1),
            "stack.next" => self.step_stack(1),
            "stack.new" => {
                if self.focus != Focus::Center {
                    bail!(t!("focus a pane of the main area first"));
                }
                self.open_in_stack(make_pane(&PaneKind::Editor, &Value::Null));
            }
            "editor.save_new" => self.save_new_file(&args)?,
            "subtab.new" => self.send_subtab(PaneEvent::NewSubTab),
            "editor.file_tabs" => {
                let at = self
                    .pane_inner(self.focused_id())
                    .map_or((1, 1), |r| (r.x, r.y));
                if !self.file_tab_menu(at, None) {
                    self.notify(t!("Not available now"));
                }
            }
            "subtab.close" => self.close_subtab()?,
            "pane.send_esc" => {
                self.dispatch_to_pane(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            }
            "editor.open" => {
                if args.is_empty() {
                    bail!(t!("usage: open <path>"));
                }
                let typed = args.join(" ");
                let path = if self.remote.workspace.is_some() {
                    PathBuf::from(typed)
                } else {
                    robotou_core::cmdline::expand_home(&typed)
                };
                self.open_file(path);
            }
            "preview.configure" => {
                self.preview_settings =
                    crate::preview::Settings::from_toml(args.first().map_or("", String::as_str))
                        .map_err(anyhow::Error::msg)?;
            }
            "files.copy" | "files.cut" | "files.paste" => self.file_clipboard(id)?,
            "files.copy_path" | "files.properties" => self.file_action(id, &args)?,
            "files.path_menu" => self.path_menu((1, 2)),
            "file.follow_memo_link"
                if args.len() == 1 && self.modal == Some(Launcher::Addon("memo")) =>
            {
                self.follow_link_from(&self.files_root(), &args[0])
                    .map_err(anyhow::Error::msg)?;
                if self.modal == Some(Launcher::Addon("memo")) {
                    self.close_modal();
                }
            }
            "file.follow_preview_link"
                if args.len() == 2
                    && self.panes[&self.focused_id()]
                        .preview_selection()
                        .as_deref()
                        == Some(std::path::Path::new(&args[0]))
                    && self.focused_kind() == PaneKind::Editor =>
            {
                self.follow_document_link(std::path::Path::new(&args[0]), &args[1])
                    .map_err(anyhow::Error::msg)?;
            }
            "file.preview" => self
                .preview_file_command(&args)
                .map_err(anyhow::Error::msg)?,
            "file.preview_follow" => self.toggle_preview_follow().map_err(anyhow::Error::msg)?,
            #[cfg(feature = "desktop")]
            "file.edit_markdown" => {
                let (path, _) = self
                    .selected_preview_path(&args)
                    .map_err(anyhow::Error::msg)?;
                self.edit_markdown(path)?;
            }
            "file.edit_source" => {
                let (path, _) = self
                    .selected_preview_path(&args)
                    .map_err(anyhow::Error::msg)?;
                if !self.fetch_remote_file(&path) {
                    self.show_in_editor(
                        "editor.open_path",
                        vec![path.to_string_lossy().into_owned()],
                    );
                }
            }
            "file.preview_web" | "file.preview_image"
                if robotou_core::graphics::cell_size().is_some() =>
            {
                self.preview_rich_command(&args)
                    .map_err(anyhow::Error::msg)?;
            }
            "file.preview_image" => self.preview_image(&args).map_err(anyhow::Error::msg)?,
            "file.preview_rich" => {
                if robotou_core::graphics::cell_size().is_none() {
                    bail!(t!("Rich preview is available in the GUI window."));
                }
                if self.modal == Some(Launcher::Mail) && args.is_empty() {
                    let (html, generation) = self
                        .modal_pane()
                        .and_then(|id| self.panes.get(&id)?.rich_mail())
                        .ok_or_else(|| anyhow::anyhow!(t!("Open an HTML message first.")))?;
                    self.close_modal();
                    self.open_rich_html(t!("Mail"), html, generation);
                } else {
                    self.preview_rich_command(&args)
                        .map_err(anyhow::Error::msg)?;
                }
            }
            #[cfg(all(feature = "desktop", target_os = "linux"))]
            "file.stream" => self.open_stream().map_err(anyhow::Error::msg)?,
            "file.preview_window" => self
                .preview_window_command(&args)
                .map_err(anyhow::Error::msg)?,
            "file.preview_web" => self
                .preview_web_command(&args)
                .map_err(anyhow::Error::msg)?,
            "file.open_outside" => self
                .open_outside_command(&args)
                .map_err(anyhow::Error::msg)?,
            "cmdline.prefill" => self.prefill_cmdline(&args),
            "files.delete_now" => {
                let paths = args
                    .first()
                    .map(PathBuf::from)
                    .into_iter()
                    .collect::<Vec<_>>();
                if let Some(message) = self.transfer_path_refusal(&paths) {
                    self.notify(message);
                } else {
                    self.delete_entry(&args);
                }
            }
            "files.rename" | "files.move" => {
                if self.relocation_paths(id, &args).is_some_and(|paths| {
                    if let Some(message) = self.transfer_path_refusal(&paths) {
                        self.notify(message);
                        true
                    } else {
                        false
                    }
                }) {
                    return Ok(());
                }
                self.relocate_entry(id, &args);
            }
            "files.move_marked" => {
                if self.marked_move_paths(&args).is_some_and(|paths| {
                    if let Some(message) = self.transfer_path_refusal(&paths) {
                        self.notify(message);
                        true
                    } else {
                        false
                    }
                }) {
                    return Ok(());
                }
                if !self.offer_to_panes("files.move_marked", &args) {
                    bail!(t!("unknown command: {other}", other = "files.move_marked"));
                }
            }
            "term.suggestions" => {
                let (enabled, _, _) = robotou_term::history::policy_values();
                let config = crate::persist::set_terminal_suggestions(!enabled)?;
                let mut policy = vec![if config.suggestions { "on" } else { "off" }.into()];
                policy.extend(config.history_exclude);
                self.run_terminal_command("term.configure_suggestions", policy)?;
                let mut requests = Vec::new();
                for (id, pane) in &mut self.panes {
                    if pane.kind() == PaneKind::Settings {
                        let mut ctx = Ctx::new();
                        let _ = pane.run_command("settings.refresh_form", &[], &mut ctx);
                        requests.push((*id, ctx.take_requests()));
                    }
                }
                for (id, batch) in requests {
                    self.process_pane_requests(id, batch);
                }
            }
            id if id.starts_with("term.") => self.run_terminal_command(id, args)?,
            // The history box is the app's; the rest of git is the panel's.
            "git.history" => self.open_git_history(&args),
            id if id.starts_with("git.") => self.run_git_command(id, args)?,
            id if id.starts_with("agent.") => self.run_agent_command(id, args)?,
            id if id.starts_with("browser.") => self.run_browser_command(id, args)?,
            "sql.connect" | "sql.create" if self.remote.workspace.is_some() && !args.is_empty() => {
                let target =
                    crate::panes::sql::target::parse(&args.join(" "), true, id == "sql.create")?;
                let args = vec![target.path];
                if !self.remote_sql_open(id, &args) {
                    self.run_sql_command(id, args)?;
                }
            }
            "sql.open_console" => self.open_sql_console(&args)?,
            id if id.starts_with("sql.") => self.run_sql_command(id, args)?,
            id if id.starts_with("plugin.") || id.starts_with("plugins.") => {
                self.run_plugin_command(id, args)?
            }
            id if id.starts_with("settings.") => self.run_settings_command(id, args)?,
            "goto.file" => self.open_palette(""),
            "project.find" => self.find_in_files(&args),
            "project.replace" => self.replace_in_files(&args),
            "project.replace_apply" => self.apply_replace(&args),
            // `cmdline.open` and `menu.open` were the command line and the shortcut menu,
            // which the palette replaced; user keymaps may still name them.
            "palette.open" | "cmdline.open" | "menu.open" => {
                self.open_palette(args.first().map_or(">", String::as_str))
            }
            "context.open" => self.open_context_menu_by_key(),
            "session.save" => {
                if let Some(name) = args.first() {
                    crate::workspaces::validate_named_session(name)?;
                    let current_identity = name.eq_ignore_ascii_case(&self.session_name);
                    if !self.persist && current_identity {
                        bail!(t!(
                            "not saving over session {name}: use session save <new name>",
                            name = self.session_name
                        ));
                    }
                    if !current_identity {
                        let lock = crate::workspaces::SessionLock::acquire(name)?;
                        if crate::workspaces::resolve_session_name(name)?.is_some() {
                            bail!(t!("session {name} already exists", name));
                        }
                        self.save_chats()?;
                        let mut captured = self.capture();
                        // Save As forks the layout, never the original checkpoint identity.
                        lock.stamp(&mut captured);
                        let carried_reopen = captured.reopen.clone();
                        let text = serde_json::to_string_pretty(&captured)?;
                        crate::workspaces::create_session(name, &lock, text.as_bytes())?;
                        crate::workspaces::set_last_session(name)?;
                        self.session_name = name.clone();
                        self.session_lock = Some(lock);
                        self.persist = true;
                        // A session saved under a name reopens the place it was saved in.
                        self.session_place = self
                            .remote
                            .workspace
                            .as_ref()
                            .map(|ws| (ws.key.clone(), ws.root.clone()))
                            .or_else(|| {
                                carried_reopen
                                    .as_ref()
                                    .map(|reopen| (reopen.target.clone(), reopen.root.clone()))
                            });
                        self.session_reopen = carried_reopen;
                        self.session_before_host = None;
                        self.session_before_host_lock = None;
                    } else {
                        self.save_now()?;
                        crate::workspaces::set_last_session(&self.session_name)?;
                    }
                } else {
                    if !self.persist {
                        bail!(t!(
                            "not saving over session {name}: use session save <new name>",
                            name = self.session_name
                        ));
                    }
                    self.save_now()?;
                    crate::workspaces::set_last_session(&self.session_name)?;
                }
                self.notify(t!("session saved: {name}", name = self.session_name));
            }
            "remote.open" => match args.first() {
                Some(target) => {
                    let root = args[1..].join(" ");
                    self.remote_open_at(target, Some(root).filter(|r| !r.trim().is_empty()));
                }
                None => self.open_host_picker(true),
            },
            "workspace.pick" => self.open_workspace_picker(),
            "changes.show" => self.show_changes(),
            "workspace.open_prompt" => self.prompt_open_folder(),
            "workspace.open_local_prompt" => self.prompt_open_local_folder(),
            "file.open_prompt" => self.open_palette(">open ./"),
            "workspace.open" => {
                let text = args.join(" ");
                if text.trim().is_empty() {
                    self.prompt_open_local_folder();
                } else {
                    self.workspace_open(&crate::workspaces::expand(&text));
                }
            }
            "session.save_prompt" => {
                self.run_command("cmdline.prefill", vec!["session save ".into()]);
            }
            "session.new_prompt" => {
                self.run_command("cmdline.prefill", vec!["session new ".into()]);
            }
            "session.rename_prompt" => {
                self.run_command(
                    "cmdline.prefill",
                    vec![format!("session rename {} ", self.session_name)],
                );
            }
            "session.delete_prompt" => {
                self.restore_workspace_picker(true, String::new(), 0);
            }
            "menu.main" => self.open_main_menu((0, 1)),
            "vault.forget" => {
                let keyring = robotou_vault::Keyring::shared();
                keyring.forget().map_err(|e| {
                    anyhow::anyhow!(t!("cannot forget the remembered passphrase: {e}", e))
                })?;
                self.notify(t!(
                    "the remembered passphrase is forgotten; [vault] remember = false keeps robotou from remembering it again"
                ));
            }
            "addon.launch" => {
                let confirmed = robotou_core::take_confirmed(&mut args);
                let addon = args
                    .first()
                    .context(t!("usage: addon.launch <addon> <launcher>"))?;
                let launcher = args
                    .get(1)
                    .context(t!("usage: addon.launch <addon> <launcher>"))?;
                self.activate_addon_launcher(addon, launcher, confirmed)?;
            }
            "addon.settings" => {
                let confirmed = robotou_core::take_confirmed(&mut args);
                let addon = args
                    .first()
                    .context(t!("usage: addon.settings <addon> <view>"))?
                    .clone();
                let view = args
                    .get(1)
                    .context(t!("usage: addon.settings <addon> <view>"))?
                    .clone();
                if !crate::addons::is_enabled(&addon) {
                    let title = crate::addons::descriptors()
                        .into_iter()
                        .find(|descriptor| descriptor.id.as_str() == addon)
                        .map_or(addon.as_str(), |descriptor| descriptor.title);
                    let title = robotou_core::i18n::tr(title);
                    if !confirmed {
                        self.ask(robotou_core::Confirm {
                            title: t!("Enable add-on {name}?", name = title),
                            message: t!("This add-on is disabled for this profile."),
                            items: vec![title.to_string()],
                            yes: t!("Enable"),
                            command: "addon.settings".into(),
                            args,
                        });
                        return Ok(());
                    }
                    crate::addons::persist_enablement(&addon, true).map_err(anyhow::Error::msg)?;
                    crate::addons::set_runtime_enabled(&addon, true).map_err(anyhow::Error::msg)?;
                    self.reconcile_addon_panes(&addon);
                }
                let contribution = crate::addons::settings(&addon, &view)
                    .context(t!("Add-on unavailable: {addon}", addon))?;
                let addon_id =
                    crate::addons::id(&addon).context(t!("Add-on unavailable: {addon}", addon))?;
                self.open_addon_main(&addon_id, &contribution.launcher, contribution.command, &[])?;
            }
            "addons.configure" => {
                let text = args.first().context(t!("missing add-on settings"))?;
                let before: std::collections::BTreeMap<_, _> = crate::addons::descriptors()
                    .into_iter()
                    .map(|descriptor| {
                        let id = descriptor.id.to_string();
                        let enabled = crate::addons::is_enabled(&id);
                        (id, enabled)
                    })
                    .collect();
                // OTP has a single process-wide, ephemeral box (see Desk::activate).
                // Drop it, including pending unlock receivers, before it can be transferred.
                if crate::addons::explicit_choice(text, "otp").map_err(anyhow::Error::msg)?
                    == Some(false)
                {
                    crate::addons::enablement_from_toml(text).map_err(anyhow::Error::msg)?;
                    if self.modal == Some(Launcher::Otp) {
                        self.close_modal();
                    }
                    if let Some(area) = self.boxes.remove(&Launcher::Otp) {
                        for id in area.layout.pane_ids() {
                            self.panes.remove(&id);
                        }
                    }
                    // An old layout can still own a live tile outside the box.
                    // Replace it in place so the layout keeps a valid pane id.
                    for pane in self.panes.values_mut() {
                        if pane.kind() == PaneKind::Otp {
                            *pane = crate::panes::retired_otp_tile(&Value::Null);
                        }
                    }
                    if crate::addons::is_enabled("otp") {
                        crate::addons::set_runtime_enabled("otp", false)
                            .map_err(anyhow::Error::msg)?;
                    }
                }
                crate::addons::configure(text).map_err(anyhow::Error::msg)?;
                if !crate::addons::usb_enabled() {
                    if matches!(self.mode, Mode::Usb(_)) {
                        self.mode = Mode::Normal;
                    }
                    #[cfg(target_os = "linux")]
                    {
                        self.usb_share = None;
                    }
                }
                for (id, enabled) in before {
                    if enabled
                        && id == "quark"
                        && crate::addons::explicit_choice(text, &id).map_err(anyhow::Error::msg)?
                            != Some(true)
                    {
                        if self.quark_mount.is_some()
                            || matches!(&self.mode, Mode::Quark(p) if p.restoring())
                        {
                            self.notify(t!("Disable Quark Drive after unmounting or restart."));
                        } else {
                            if matches!(self.mode, Mode::Quark(_)) {
                                self.mode = Mode::Normal;
                            }
                            crate::addons::set_runtime_enabled(&id, false)
                                .map_err(anyhow::Error::msg)?;
                        }
                    } else if enabled
                        && matches!(id.as_str(), "todo" | "calendar" | "memo" | "contacts")
                        && crate::addons::explicit_choice(text, &id).map_err(anyhow::Error::msg)?
                            == Some(false)
                    {
                        if self.modal.is_some_and(|l| l.label() == id) {
                            self.close_modal();
                        }
                        crate::addons::set_runtime_enabled(&id, false)
                            .map_err(anyhow::Error::msg)?;
                        self.reconcile_addon_panes(&id);
                    } else if !enabled && crate::addons::is_enabled(&id) {
                        self.reconcile_addon_panes(&id);
                    }
                }
            }
            "app.settings" => self.open_modal(Launcher::Settings),
            "launcher.toggle" => {
                let launcher = args
                    .first()
                    .and_then(|name| Launcher::from_label(name))
                    .ok_or_else(|| {
                        anyhow::anyhow!(t!("launcher.toggle needs otp, db, mail or settings"))
                    })?;
                self.toggle_modal(launcher);
            }
            "modal.close" => self.close_modal(),
            "remote.close" => self.remote_close(),
            "remote.terminal" => self.remote_terminal(),
            "remote.terminal_new" => self.remote_terminal_new(args.first().map(String::as_str)),
            "remote.layout_save" => self.ask_layout_save()?,
            "remote.layout_history" => self.request_layout_history()?,
            "remote.layout_pick" => self.pick_layout_history(&args)?,
            "remote.layout_restore" => self.share_layout(None)?,
            "remote.push" => self.remote_push(),
            "remote.overwrite" => self.remote_overwrite(),
            "remote.revert" => self.remote_revert(),
            "files.changed" => self.files_changed(&args),
            "remote.diff" => self.remote_diff(),
            "remote.forward" => match args.first() {
                Some(spec) => self.remote_forward(spec),
                None => self.notify(t!(
                    "usage: remote forward <port>, <local>:<remote> or <local>:<host>:<remote>"
                )),
            },
            "remote.unforward" => self.remote_unforward(&args.join(" ")),
            "remote.forwards" => self.remote_list_forwards(),
            "remote.server_install" => self.remote_server_install(&args),
            "remote.server_remove" => self.remote_server_remove(args.first().map(String::as_str)),
            "remote.ports" => self.open_ports(),
            "remote.usb" | "remote.usb.list" => {
                if !crate::addons::usb_enabled() {
                    bail!(t!("Enable USB mapping in Settings → Advanced features."));
                }
                if !args.is_empty() {
                    bail!(t!("Usage: usb or remote usb list"));
                }
                self.overlay_scrollbar_content.changed();
                self.mode = Mode::Usb(self.usb_picker());
            }
            "ssh.connect" => match args.first() {
                Some(destination) => {
                    self.ssh_connect(destination);
                }
                None => self.open_host_picker(false),
            },
            "ssh.disconnect" => self.ssh_disconnect(),
            #[cfg(target_os = "linux")]
            "ssh.route" => self.ssh_route_menu(&args)?,
            #[cfg(target_os = "linux")]
            "ssh.redial" => self.confirm_redial(&mut args)?,
            #[cfg(target_os = "linux")]
            "session.connections" => self.open_connections(),
            "ssh.status" => {
                let text = self
                    .remote
                    .connection_details(Instant::now())
                    .map(|lines| lines.join("\n"))
                    .unwrap_or_else(|| t!("SSH: not connected"));
                self.notify(text);
            }
            #[cfg(any(target_os = "linux", windows))]
            "session.popout" => self.toggle_project_window()?,
            "session.manage" => self.management_menu(),
            "session.running" => self.running_menu(false),
            "session.activity" => self.running_menu(true),
            #[cfg(any(target_os = "linux", windows))]
            "session.recover" | "session.discard_drafts" => {
                self.review_drafts(id == "session.discard_drafts")?;
            }
            "session.next" | "session.prev" => self.desk.cycle(id == "session.next"),
            "session.focus" => {
                if let Some(slot) = args.first().and_then(|id| id.parse().ok()) {
                    self.request_slot(slot, args.get(1).map(String::as_str));
                }
            }
            "session.load" => {
                let name = args.first().context(t!("usage: session load <session>"))?;
                self.session_load(name)?;
            }
            "session.new" => {
                let name = args.first().context(t!("usage: session new <session>"))?;
                self.session_new(name)?;
            }
            "session.rename" => {
                let old = args
                    .first()
                    .context(t!("usage: session rename <old> <new>"))?;
                let new = args
                    .get(1)
                    .context(t!("usage: session rename <old> <new>"))?;
                let resolved = crate::workspaces::resolve_session_name(old)?.ok_or_else(|| {
                    anyhow::anyhow!(t!("session {name} does not exist", name = old))
                })?;
                if resolved == self.session_name {
                    let lock = self.session_lock.as_mut().context(t!(
                        "session {name} is open in a running robotou",
                        name = resolved
                    ))?;
                    crate::workspaces::rename_owned_session(&resolved, new, lock)?;
                    self.session_name = new.clone();
                } else if self.session_before_host.as_deref() == Some(resolved.as_str()) {
                    let lock = self.session_before_host_lock.as_mut().context(t!(
                        "session {name} is open in a running robotou",
                        name = resolved
                    ))?;
                    crate::workspaces::rename_owned_session(&resolved, new, lock)?;
                    self.session_before_host = Some(new.clone());
                } else {
                    crate::workspaces::rename_session(&resolved, new)?;
                }
                self.notify(t!("session {old} renamed to {new}", old, new));
            }
            "session.delete" => {
                let confirmed = robotou_core::take_confirmed(&mut args);
                let name = args
                    .first()
                    .context(t!("usage: session delete <session>"))?
                    .clone();
                crate::workspaces::validate_named_session(&name)?;
                if self.session_name == name
                    || self.session_before_host.as_deref() == Some(name.as_str())
                {
                    bail!(t!("session {name} is open; it cannot be deleted", name));
                }
                if !confirmed {
                    self.ask(robotou_core::Confirm {
                        title: t!("Delete session {name}?", name),
                        message: t!("The saved session will be permanently deleted."),
                        items: vec![name.clone()],
                        yes: t!("Delete session"),
                        command: "session.delete".into(),
                        args,
                    });
                    return Ok(());
                }
                let resolved = crate::workspaces::resolve_session_name(&name)?
                    .ok_or_else(|| anyhow::anyhow!(t!("session {name} does not exist", name)))?;
                if self.session_name == resolved
                    || self.session_before_host.as_deref() == Some(resolved.as_str())
                {
                    bail!(t!(
                        "session {name} is open; it cannot be deleted",
                        name = resolved
                    ));
                }
                crate::workspaces::delete_session(&resolved)?;
                self.notify(t!("session {name} deleted", name));
            }
            "workspace.prune" => {
                let confirmed = robotou_core::take_confirmed(&mut args);
                if !confirmed {
                    let plan = crate::workspaces::prune_plan()?;
                    if plan.is_empty() {
                        self.notify(t!("No missing workspaces to prune."));
                        return Ok(());
                    }
                    let approved = serde_json::to_string(&plan)?;
                    self.ask(robotou_core::Confirm {
                        title: t!("Prune missing workspaces?"),
                        message: t!(
                            "Only the following confirmed-missing workspaces will be deleted."
                        ),
                        items: plan.labels(),
                        yes: t!("Prune workspaces"),
                        command: "workspace.prune".into(),
                        args: vec![approved],
                    });
                    return Ok(());
                }
                let approved: crate::workspaces::PrunePlan =
                    serde_json::from_str(args.first().context("missing approved prune plan")?)?;
                let result = crate::workspaces::prune_workspaces(&approved)?;
                self.notify(t!(
                    "pruned {recent} recent workspace(s) and {sessions} folder session(s)",
                    recent = result.recent_removed,
                    sessions = result.sessions_removed
                ));
            }
            #[cfg(any(target_os = "linux", windows))]
            "app.quit" | "app.detach" if self.desk.secondary => self.desk.recall = true,
            // Keep the ordinary confirmed “leave terminals running” choice separate:
            // that closes this workspace, whereas a direct detach parks the entire desk.
            #[cfg(any(target_os = "linux", windows))]
            "app.detach"
                if self.desk.display == crate::resident::Attachment::Connected
                    && args.is_empty() =>
            {
                self.desk.display = crate::resident::Attachment::Detaching;
            }
            "app.quit" | "app.detach" if self.replace_is_applying() => {
                self.notify(t!("replacements are still being applied"));
            }
            "app.quit" | "app.detach" => {
                self.workspace_switch_armed = false;
                let confirmed = robotou_core::take_confirmed(&mut args);
                let unsaved = self.unsaved_files();
                let unanswered = self.unanswered_move();
                let transfer_running = self.transfer_running();
                let quit = id == "app.quit";
                let (kept, temporary) = self
                    .panes
                    .get(&self.docks.terminal)
                    .map_or((false, false), |pane| pane.terminal_exit_options());
                let can_keep = kept
                    || self
                        .remote
                        .workspace
                        .as_ref()
                        .is_some_and(|ws| !ws.terminals.is_empty());
                let losing_work = !unsaved.is_empty() || unanswered.is_some() || transfer_running;
                if !confirmed && !self.quit_armed && (quit || temporary || losing_work) {
                    self.quit_armed = true;
                    let mut message = Vec::new();
                    if quit && can_keep {
                        message.push(t!("Keep terminals running or close them?"));
                    }
                    if temporary {
                        message.push(t!("Temporary terminals will close."));
                    }
                    if !can_keep && !temporary && !losing_work {
                        message.push(t!("Press Esc to stay."));
                    }
                    if let Some(path) = &unanswered {
                        message.push(t!(
                            "The host has not said whether {path} was moved.",
                            path = path.to_string()
                        ));
                    }
                    if !unsaved.is_empty() {
                        message.push(if quit {
                            t!("These files have unsaved changes; quitting loses them.")
                        } else {
                            t!("These files have unsaved changes; detaching loses them.")
                        });
                    }
                    if transfer_running {
                        message.push(t!(
                            "A file transfer is running. It will stop before the next file; completed copies will remain."
                        ));
                    }
                    let offer_keep = quit && can_keep;
                    self.ask_then(
                        robotou_core::Confirm {
                            title: if self.desk.tabs.len() > 1 {
                                t!("Close session {name}?", name = self.session_name)
                            } else if quit || !can_keep {
                                t!("Quit robotou?")
                            } else {
                                t!("Detach from robotou?")
                            },
                            message: message.join(" "),
                            items: unsaved,
                            yes: if offer_keep {
                                t!("Close terminals")
                            } else if quit && losing_work {
                                t!("Quit anyway")
                            } else if quit {
                                t!("Quit")
                            } else {
                                t!("Detach anyway")
                            },
                            command: id.into(),
                            args,
                        },
                        if offer_keep {
                            crate::confirm::Then::Quit
                        } else {
                            crate::confirm::Then::Run
                        },
                    );
                    return Ok(());
                }
                self.quit_armed = false;
                self.close_confirm();
                let deadline = Instant::now() + crate::remote::QUIT_WAIT;
                self.prepare_previews_to_close_before(deadline);
                for document in self.file_web.document_refs() {
                    for pane in self.panes.values_mut() {
                        pane.revoke_web_document(document);
                    }
                }
                self.file_web.close_all_sessions();
                self.pending_web_previews.clear();
                if self.transfer_running() {
                    self.stop_active_transfer();
                    self.notify(t!(
                        "stopping transfer before quitting; run quit again when it finishes"
                    ));
                    return Ok(());
                }
                // Only now: this stops running SQL.
                self.prepare_panes_to_close();
                if let Err(message) = self.remote_file_ops_ready_to_leave() {
                    if self.unanswered_move().is_none() {
                        self.notify(message);
                        return Ok(());
                    }
                }
                // No more prompts can veto this exit. Stop motion reports before waiting
                // for debuggers, terminals and language servers with nobody reading input.
                if self.desk.tabs.len() < 2 {
                    crate::term_setup::stop_mouse_capture();
                }
                self.remote.cancel_opening();
                if id == "app.quit" {
                    // Start both debugger stops before either one gets the shared wait.
                    self.cancel_debug_start();
                    if let Some(session) = self.debug.session.as_mut().filter(|s| !s.ended()) {
                        session.stop_now(deadline);
                    }
                    self.wait_for_cancelled_debug_starts_before(deadline);
                    self.run_on_terminal("term.end_kept", &[]);
                    self.end_remote_terminals(deadline);
                } else {
                    // Both are told first, then share the wait.
                    self.cancel_debug_start();
                    if let Some(pane) = self.panes.get_mut(&self.docks.terminal) {
                        pane.detach_host_terminals(deadline);
                    }
                    self.wait_for_cancelled_debug_starts_before(deadline);
                    if let Some(pane) = self.panes.get_mut(&self.docks.terminal) {
                        pane.wait_host_terminals(deadline);
                    }
                    self.detached = can_keep;
                }
                if let Some(connection) = self.remote.connection.as_mut() {
                    connection.set_auto_reconnect(false);
                }
                if let Err(err) = self.save_now() {
                    self.alert(t!("save failed: {err}", err));
                }
                self.lsp.shutdown_all();
                self.quit = true;
            }
            #[cfg(feature = "desktop")]
            "desktop.background" => {
                if robotou_core::graphics::cell_size().is_none() {
                    bail!(t!("Open workspace backgrounds in the desktop window."))
                }
                self.background_requested = true;
            }
            #[cfg(feature = "desktop")]
            "screen.capture" => self.capture.start(crate::capture::Source::Screen)?,
            #[cfg(feature = "desktop")]
            "screen.otp_clipboard" => self.capture.start(crate::capture::Source::Clipboard)?,
            #[cfg(feature = "desktop")]
            "screen.otp_file" => self.capture.start(crate::capture::Source::File)?,
            "keys.show" => self.show_keys(),
            "lsp.jump" => {
                let path = args
                    .first()
                    .context(t!("usage: lsp.jump <path> <line> <col>"))?;
                let number = |i: usize| args.get(i).and_then(|s| s.parse::<u32>().ok());
                let pos = LspPos::new(number(1).unwrap_or(0), number(2).unwrap_or(0));
                self.jump_to(PathBuf::from(path), pos);
            }
            "lsp.status" => self.lsp_command(&args)?,
            "lsp.manage" => self.manage_lsp()?,
            "lsp.project" => self.review_lsp_project()?,
            "jobs.list" => self.open_jobs(),
            "app.update" => self.update_command(args),
            "lsp.install_answer" => self.answer_lsp_install(&args)?,
            "problems.open" => self.open_problems(true),
            "sync.calendar_setup" => {
                robotou_core::take_confirmed(&mut args);
                if !args.is_empty() {
                    bail!(t!("Not available now"));
                }
                self.launch_addon("calendar", "calendar", false, Some("sync.calendar_setup"))?;
            }
            "sync.settings" => {
                let field = crate::sync_hub::setup_field(&self.focused_kind()).unwrap_or("sync");
                self.run_settings_command("settings.show", vec![field.into()])?;
            }
            "sync.center" => self.open_sync_center(),
            "sync.now" => self.sync_view.request(crate::sync_hub::Request::All),
            "sync.retry" => self.sync_view.request(crate::sync_hub::Request::Retry),
            "sync.history" => {
                let history = if self.sync_view.history.is_empty() {
                    t!("No sync attempts yet.")
                } else {
                    self.sync_view.history.to_string()
                };
                self.show_in_editor(
                    "editor.open_scratch",
                    vec![t!("Sync history"), String::new(), history],
                );
            }
            "messages.show" => self.show_messages(),
            "messages.pending" => self.desk.notification = Some(crate::notices::Action::Pending),
            "messages.open" => {
                if let Some(id) = args.first().and_then(|s| s.parse().ok()) {
                    self.open_notice_source(id);
                } else if args.is_empty() {
                    self.act_on_notification(false);
                }
            }
            "help.sponsor" => self.open_modal(Launcher::Support),
            "messages.dismiss" if self.modal == Some(Launcher::Messages) => {
                self.act_on_notification(true)
            }
            "messages.dismiss" => self.notices.dismiss(),
            "messages.clear" => {
                self.notices.clear();
                if self.modal == Some(Launcher::Messages) {
                    self.show_messages();
                }
            }
            "ui.reload_status_metrics" => {
                self.sync_view.reload = true;
                if let Some(text) = args.first() {
                    if let Ok(order) = crate::persist::ui_launcher_order(text) {
                        self.launcher_order = order;
                    }
                    if let Ok(config) = crate::persist::ui_status_metrics(text) {
                        self.apply_status_metrics_config(config);
                    }
                }
            }
            "menu.bar" => {
                let index = args.first().and_then(|a| a.parse().ok()).unwrap_or(0);
                self.open_menu(index);
            }
            id if id.starts_with("debug.") => self.debug_command(id, &args),
            "sessions.devices" | "sessions.telnet" | "sessions.serial" => {
                self.open_devices(id, &args)?
            }
            id if id.starts_with("sessions.") => self.sessions_command(id, &args)?,
            "nav.back" => self.nav_back(),
            "nav.forward" => self.nav_forward(),
            "editor.open_path" | "editor.open_at" | "editor.open_remote_copy"
                if args.first().is_some_and(|arg| {
                    let path = PathBuf::from(arg);
                    let path = if path.is_absolute() {
                        path
                    } else {
                        self.files_root().join(path)
                    };
                    self.replace_writes_path(&path)
                }) =>
            {
                self.notify(t!(
                    "that file is being replaced; open it when applying finishes"
                ));
            }
            other => {
                if !self.offer_to_panes(other, &args) {
                    bail!(t!("unknown command: {other}", other));
                }
            }
        }
        Ok(())
    }

    fn switch_tab(&mut self, step: impl FnOnce(&mut Workspace) -> bool) {
        if step(&mut self.ws) {
            self.after_tab_change();
        }
    }

    /// Keeps focus valid after the active tab changed: a hidden dock loses focus and the
    /// centre focus must be a leaf of the active layout.
    pub(crate) fn after_tab_change(&mut self) {
        // A tab shown closes the box over it.
        if self.focus == Focus::Modal {
            self.close_modal();
        }
        self.zoomed = false;
        self.refresh_git_badge();
        self.normalize_focus();
    }

    fn normalize_focus(&mut self) {
        if let Focus::Dock(kind) = self.focus {
            if !kind.visible(self.ws.active_tab()) {
                self.focus = Focus::Center;
            }
        }
        let tab = self.ws.active_tab_mut();
        if !tab.layout.contains(tab.focus) {
            if let Some(first) = tab.layout.pane_ids().first().copied() {
                tab.focus = first;
            }
        }
    }

    fn notify_terminal_assistance_focus(&mut self) {
        let focused = self.application_focused
            && self.focus == Focus::Dock(DockKind::Terminal)
            && DockKind::Terminal.visible(self.ws.active_tab());
        let args = [if focused {
            "on".to_string()
        } else {
            "off".to_string()
        }];
        if let Some(pane) = self.panes.get_mut(&self.docks.terminal) {
            pane.run_command("term.assistance_focus", &args, &mut Ctx::new());
        }
    }

    pub fn set_application_focused(&mut self, focused: bool) {
        if !focused {
            self.prefix.pending = false;
        }
        if self.application_focused != focused {
            self.application_focused = focused;
            self.notify_terminal_assistance_focus();
        }
    }

    pub(crate) fn application_focused(&self) -> bool {
        self.application_focused
    }

    /// Focuses a pane by id; a dock id focuses that dock, anything else the centre.
    pub fn focus_pane(&mut self, id: PaneId) {
        if let Some(launcher) = self.box_of(id) {
            if let Some(area) = self.boxes.get_mut(&launcher) {
                area.focus = id;
                area.layout.show(id);
            }
            self.open_modal(launcher);
            self.note_editor_focus();
            self.notify_terminal_assistance_focus();
            return;
        }
        match self.docks.kind_of(id) {
            Some(kind) => {
                self.focus = Focus::Dock(kind);
                self.refresh_git_on_focus();
            }
            None => {
                self.focus = Focus::Center;
                let tab = self.ws.active_tab_mut();
                tab.focus = id;
                tab.layout.show(id);
            }
        }
        // A pane outside the open box took the focus: the box closes now, not at the next draw.
        self.settle_modal();
        self.note_editor_focus();
        self.notify_terminal_assistance_focus();
    }

    /// `files.changed`, from the files tree's watch: these paths changed (`*`: anything may
    /// have). Open files follow (here from disk, in a remote workspace from the host), and the
    /// git panel and the tree's badges refresh.
    pub(crate) fn files_changed(&mut self, args: &[String]) {
        self.plugin_files_changed(args);
        let all = args.iter().any(|a| a == "*");
        let paths: Vec<PathBuf> = args
            .iter()
            .filter(|a| *a != "*")
            .map(PathBuf::from)
            .collect();
        if all || paths.iter().any(|p| moves_git(p)) {
            self.refresh_git_badge();
            let _ = self.run_git_command("git.refresh", Vec::new());
        }
        let open: Vec<PathBuf> = self
            .panes
            .values()
            .flat_map(|p| p.open_file_paths())
            .collect();
        let touched: Vec<PathBuf> = open
            .into_iter()
            .filter(|o| {
                all || paths
                    .iter()
                    .any(|p| p == o || robotou_core::same_file(p, o))
            })
            .collect();
        if touched.is_empty() {
            return;
        }
        for path in &touched {
            let event = PaneEvent::FilesChanged(Some(path.clone()));
            for pane in self
                .panes
                .values_mut()
                .filter(|pane| matches!(pane.kind(), PaneKind::Preview | PaneKind::Editor))
            {
                pane.handle_event(&event, &mut Ctx::new());
            }
        }
        if self.remote.workspace.is_some() {
            for path in touched {
                self.remote_follow_host(&path);
            }
            return;
        }
        let args: Vec<String> = touched
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let editors: Vec<_> = self
            .panes
            .iter()
            .filter(|(_, p)| p.kind() == PaneKind::Editor)
            .map(|(id, _)| *id)
            .collect();
        for id in editors {
            let mut ctx = Ctx::new();
            if let Some(pane) = self.panes.get_mut(&id) {
                pane.run_command("editor.follow_disk", &args, &mut ctx);
            }
            self.process_pane_requests(id, ctx.take_requests());
        }
    }

    /// The git panel refreshes when it gets focus, so the log and changes are current.
    fn refresh_git_on_focus(&mut self) {
        self.refresh_git_badge();
        if self.focus == Focus::Dock(DockKind::Git) {
            let _ = self.run_git_command("git.refresh", Vec::new());
        }
    }

    fn move_focus(&mut self, dir: Direction) {
        // In a box, between its panes.
        let rects = if self.focus == Focus::Modal {
            self.box_rects()
        } else {
            self.pane_rects(self.screen)
        };
        if let Some(next) = neighbor_in(&rects, self.focused_id(), dir) {
            self.focus_pane(next);
        }
    }

    pub(crate) fn split_focused(&mut self, dir: SplitDir) -> anyhow::Result<()> {
        if self.focus == Focus::Dock(DockKind::Terminal) && self.modal.is_none() {
            let terminal = self.docks.terminal;
            self.sync_terminal_size();
            let before = self
                .panes
                .get(&terminal)
                .and_then(|p| {
                    (p.as_ref() as &dyn std::any::Any).downcast_ref::<robotou_term::TerminalPane>()
                })
                .and_then(|p| p.active_session_id());
            if self.remote.workspace.is_some() {
                self.remote_terminal_new(None);
            } else {
                self.run_terminal_command("term.new", vec![])?;
            }
            if let Some(before) = before {
                if let Some(term) = self.panes.get_mut(&terminal).and_then(|p| {
                    (p.as_mut() as &mut dyn std::any::Any)
                        .downcast_mut::<robotou_term::TerminalPane>()
                }) {
                    term.split_from(before, matches!(dir, SplitDir::Right));
                }
            }
            return Ok(());
        }
        if self.focus != Focus::Center {
            bail!(t!("focus a centre pane to split it"));
        }
        let new = self.ws.alloc_pane_id();
        let tab = self.ws.active_tab_mut();
        let target = tab.focus;
        if !tab.layout.split(target, dir, new) {
            bail!(t!("cannot split here"));
        }
        tab.focus = new;
        let pane = make_pane(&PaneKind::Editor, &Value::Null);
        self.insert_pane(new, pane);
        self.note_editor_focus();
        Ok(())
    }

    /// Whether the pane `id` of the main area can be closed. The last one of a workspace tab can
    /// when it was opened into it; an empty editor takes its place. In a box, its tabs can.
    pub(crate) fn can_close(&self, id: PaneId) -> bool {
        // In a box: its tabs (the DB box's consoles).
        if let Some(launcher) = self.box_of(id) {
            return self
                .panes
                .get(&id)
                .is_some_and(|p| launcher.closes(&p.kind()));
        }
        let ids = self.ws.active_tab().layout.pane_ids();
        ids.contains(&id) && (ids.len() > 1 || self.was_opened(id))
    }

    /// Whether the pane `id` was opened into its tab, not the one the tab is for.
    fn was_opened(&self, id: PaneId) -> bool {
        self.panes.get(&id).is_some_and(|pane| {
            !matches!(
                pane.kind(),
                PaneKind::Editor
                    | PaneKind::Browser
                    | PaneKind::Otp
                    | PaneKind::Settings
                    | PaneKind::Placeholder(_)
            )
        })
    }

    /// `subtab.close`: the focused pane's sub-tab, or the pane when it is one of the main area
    /// without any.
    fn close_subtab(&mut self) -> anyhow::Result<()> {
        let id = self.focused_id();
        let whole = self.focus == Focus::Center
            && self.focused_sub_tab_count() == 0
            && self.focused_kind() != PaneKind::Settings
            && self.can_close(id);
        if whole {
            return self.close_focused(false);
        }
        self.send_subtab(PaneEvent::CloseSubTab);
        Ok(())
    }

    pub(crate) fn prepare_panes_to_close(&mut self) {
        for pane in self.panes.values_mut() {
            pane.prepare_close();
        }
    }

    pub(crate) fn prepare_previews_to_close_before(&mut self, deadline: Instant) {
        for pane in self
            .panes
            .values_mut()
            .filter(|pane| matches!(pane.kind(), PaneKind::Preview | PaneKind::Editor))
        {
            pane.prepare_close_before(deadline);
        }
    }

    /// The checks before the pane `id` closes: replacements being applied, a console's draft,
    /// unsaved files (asked about in the confirm box), `closable` (else the last pane stays) and
    /// operations running on a host. Stops the pane's work when it may close.
    /// False when the confirm box was opened instead: the pane stays until the user agrees.
    fn ready_to_close(
        &mut self,
        id: PaneId,
        closable: bool,
        confirmed: bool,
    ) -> anyhow::Result<bool> {
        if self
            .panes
            .get(&id)
            .is_some_and(|pane| pane.kind() == PaneKind::Replace)
            && self.replace_is_applying()
        {
            bail!(t!("replacements are still being applied"));
        }
        // A console with a draft asks once: the draft goes with it.
        let has_draft = self.panes.get(&id).is_some_and(|p| {
            p.kind() == PaneKind::Sql
                && p.save_state()["draft"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty())
        });
        // So do unsaved files, a message being written, an open transaction.
        let unsaved = self
            .panes
            .get(&id)
            .map(|p| p.unsaved_files())
            .unwrap_or_default();
        if !closable {
            bail!(t!("cannot close the last pane"));
        }
        if !confirmed && (has_draft || !unsaved.is_empty()) {
            let mut items = Vec::new();
            if has_draft {
                items.push(t!("the console's SQL draft"));
            }
            items.extend(unsaved);
            self.ask(robotou_core::Confirm {
                title: t!("Close without saving?"),
                message: t!("This pane has work that is not saved; closing it loses it."),
                items,
                yes: t!("Close and discard"),
                command: "pane.close".into(),
                args: Vec::new(),
            });
            return Ok(false);
        }
        // Only now: this stops running SQL.
        if let Some(pane) = self.panes.get_mut(&id) {
            pane.prepare_close();
        }
        self.sync_remote_copy_operations();
        let remote_operation = self.remote.workspace.as_ref().is_some_and(|ws| {
            self.panes.get(&id).is_some_and(|pane| {
                pane.active_file_operations()
                    .iter()
                    .any(|path| ws.copies.rel(path).is_some())
            })
        });
        if remote_operation {
            bail!(t!("wait for the operation to finish first"));
        }
        Ok(true)
    }

    /// Closes the focused pane; one with unsaved work is asked about first, unless `confirmed`.
    fn close_focused(&mut self, confirmed: bool) -> anyhow::Result<()> {
        match self.focus {
            Focus::Modal => {
                let id = self.focused_id();
                let Some(launcher) = self.box_of(id) else {
                    self.close_modal();
                    return Ok(());
                };
                // A box's panel, or its only pane, stays for the next time the box opens.
                if !self
                    .panes
                    .get(&id)
                    .is_some_and(|p| launcher.closes(&p.kind()))
                {
                    self.close_modal();
                    return Ok(());
                }
                if !self.ready_to_close(id, true, confirmed)? {
                    return Ok(());
                }
                // The DB box always keeps one live console. Its last console is replaced at the
                // exact layout position, retaining every surrounding split, ratio and stack.
                let replacement = if launcher == Launcher::Db {
                    let has_other_console = self.boxes[&launcher]
                        .pane_ids()
                        .into_iter()
                        .filter(|pane_id| *pane_id != id)
                        .any(|pane_id| {
                            self.panes
                                .get(&pane_id)
                                .is_some_and(|pane| pane.kind() == PaneKind::Sql)
                        });
                    (!has_other_console).then(|| self.new_blank_console())
                } else {
                    None
                };
                if let Some(blank) = replacement {
                    let area = self.boxes.get_mut(&launcher).expect("the box of a pane");
                    let mut layout = area.layout.clone();
                    if !layout.replace(id, blank) {
                        self.panes.remove(&blank);
                        bail!(t!("cannot place a replacement SQL console"));
                    }
                    area.layout = layout;
                    area.focus = blank;
                    self.panes.remove(&id);
                    self.retire_preserved_session_record(id);
                } else {
                    let only = self.boxes[&launcher].pane_ids().len() == 1;
                    if only {
                        self.boxes.remove(&launcher);
                        self.panes.remove(&id);
                        self.retire_preserved_session_record(id);
                        self.close_modal();
                    } else {
                        let area = self.boxes.get_mut(&launcher).expect("the box of a pane");
                        let stack = area.layout.stack_of(id);
                        let mut layout = area.layout.clone();
                        if !layout.remove(id) {
                            bail!(t!("cannot remove pane from its box"));
                        }
                        let shown = layout.rects(Rect::new(0, 0, 200, 100));
                        let Some(next) = shown
                            .iter()
                            .map(|(pane_id, _)| *pane_id)
                            .find(|pane_id| stack.contains(pane_id))
                            .or_else(|| shown.first().map(|(pane_id, _)| *pane_id))
                        else {
                            bail!(t!("box has no pane after close"));
                        };
                        area.layout = layout;
                        area.focus = next;
                        self.panes.remove(&id);
                        self.retire_preserved_session_record(id);
                    }
                }
            }
            Focus::Dock(kind) => {
                kind.set_visible(self.ws.active_tab_mut(), false);
                self.focus = Focus::Center;
                self.normalize_focus();
            }
            Focus::Center => {
                let id = self.ws.active_tab().focus;
                let closable = self.can_close(id);
                if !self.ready_to_close(id, closable, confirmed)? {
                    return Ok(());
                }
                if self.ws.active_tab().layout.pane_ids().len() == 1 {
                    let editor = self.ws.alloc_pane_id();
                    self.insert_pane(editor, make_pane(&PaneKind::Editor, &Value::Null));
                    self.ws.active_tab_mut().layout.stack_onto(id, editor);
                }
                let tab = self.ws.active_tab_mut();
                let ids = tab.layout.pane_ids();
                let index = ids.iter().position(|p| *p == id).unwrap_or(0);
                let stack = tab.layout.stack_of(id);
                tab.layout.remove(id);
                let remaining = tab.layout.pane_ids();
                tab.focus = remaining[index.saturating_sub(1).min(remaining.len() - 1)];
                // Closing a tab of a stack focuses the tab shown in its place.
                if stack.len() > 1 {
                    let shown = tab.layout.rects(Rect::new(0, 0, 200, 100));
                    if let Some((next, _)) = shown.into_iter().find(|(p, _)| stack.contains(p)) {
                        tab.focus = next;
                    }
                }
                self.panes.remove(&id);
                self.retire_preserved_session_record(id);
            }
        }
        self.refresh_replace_open_epochs();
        Ok(())
    }

    fn resize_focused(&mut self, dir: Direction) -> anyhow::Result<()> {
        match self.focus {
            Focus::Modal => bail!(t!("a box keeps its size")),
            Focus::Center => {
                let tab = self.ws.active_tab_mut();
                let id = tab.focus;
                if !tab.layout.resize(id, dir, RESIZE_STEP) {
                    bail!(t!("no split to resize that way"));
                }
            }
            Focus::Dock(kind) => {
                self.ws.docks = self.resized_dock(kind, dir)?;
            }
        }
        Ok(())
    }

    fn resized_dock(
        &self,
        kind: DockKind,
        dir: Direction,
    ) -> anyhow::Result<robotou_core::DockSizes> {
        let mut sizes = self.ws.docks;
        if kind == DockKind::Git {
            let geo = self.geometry(self.screen);
            if let Some(git) = geo.git.filter(|g| g.width > geo.left.width) {
                let step = match dir {
                    Direction::Up => DOCK_STEP,
                    Direction::Down => -DOCK_STEP,
                    _ => bail!(t!("nothing to resize in that direction")),
                };
                let height = grow(git.height, step, 4, (geo.body.height - 8).min(60));
                if height != git.height {
                    sizes.git_height = height;
                }
                return Ok(sizes);
            }
        }
        match (kind, dir) {
            (DockKind::Files | DockKind::Git, Direction::Right) => {
                sizes.left_width = grow(sizes.left_width, DOCK_STEP, 10, 120)
            }
            (DockKind::Files | DockKind::Git, Direction::Left) => {
                sizes.left_width = grow(sizes.left_width, -DOCK_STEP, 10, 120)
            }
            (DockKind::Agent, Direction::Left) => {
                sizes.right_width = grow(sizes.right_width, DOCK_STEP, 10, 120)
            }
            (DockKind::Agent, Direction::Right) => {
                sizes.right_width = grow(sizes.right_width, -DOCK_STEP, 10, 120)
            }
            (DockKind::Terminal, Direction::Up) => {
                sizes.bottom_height = grow(sizes.bottom_height, DOCK_STEP, 3, 60)
            }
            (DockKind::Terminal, Direction::Down) => {
                sizes.bottom_height = grow(sizes.bottom_height, -DOCK_STEP, 3, 60)
            }
            _ => bail!(t!("nothing to resize in that direction")),
        }
        Ok(sizes)
    }

    fn open_resize_menu(&mut self) -> anyhow::Result<()> {
        use crate::context_menu::ContextMenu;
        let mut menu = ContextMenu {
            question: Some(t!("Resize pane")),
            at: self
                .pane_inner(self.focused_id())
                .map_or((1, 1), |r| (r.x, r.y)),
            ..Default::default()
        };
        for (dir, name, label) in [
            (Direction::Left, "left", "← Left"),
            (Direction::Right, "right", "→ Right"),
            (Direction::Up, "up", "↑ Up"),
            (Direction::Down, "down", "↓ Down"),
        ] {
            let available = match self.focus {
                Focus::Modal => bail!(t!("a box keeps its size")),
                Focus::Dock(kind) => self
                    .resized_dock(kind, dir)
                    .is_ok_and(|sizes| sizes != self.ws.docks),
                Focus::Center => {
                    let tab = self.ws.active_tab();
                    let mut layout = tab.layout.clone();
                    layout.resize(tab.focus, dir, RESIZE_STEP) && layout != tab.layout
                }
            };
            if available {
                let command = format!("pane.resize {name}");
                menu.keys.push(self.chord_of(&command));
                menu.items.push(robotou_core::MenuItem {
                    key: String::new(),
                    label: label.into(),
                    command: command.as_str().into(),
                });
            }
        }
        if menu.items.is_empty() {
            bail!(t!("no split to resize that way"));
        }
        self.mode = Mode::Context(menu);
        Ok(())
    }

    /// Hides every panel, leaving the editor area; again brings back those it hid.
    fn hide_all_docks(&mut self) {
        let shown: Vec<DockKind> = DockKind::ALL
            .into_iter()
            .filter(|kind| kind.visible(self.ws.active_tab()))
            .collect();
        if shown.is_empty() {
            for kind in std::mem::take(&mut self.hidden_docks) {
                kind.set_visible(self.ws.active_tab_mut(), true);
            }
        } else {
            for kind in &shown {
                kind.set_visible(self.ws.active_tab_mut(), false);
            }
            self.hidden_docks = shown;
            self.focus = Focus::Center;
            self.normalize_focus();
        }
        self.notify_terminal_assistance_focus();
    }

    /// JetBrains rule: hidden → show and focus; shown but not focused → focus; focused → hide.
    pub(crate) fn toggle_dock(&mut self, kind: DockKind) {
        let visible = kind.visible(self.ws.active_tab());
        if !visible {
            kind.set_visible(self.ws.active_tab_mut(), true);
            if kind == DockKind::Terminal {
                self.sync_terminal_size();
            }
            self.focus = Focus::Dock(kind);
        } else if self.focus != Focus::Dock(kind) {
            self.focus = Focus::Dock(kind);
        } else {
            kind.set_visible(self.ws.active_tab_mut(), false);
            self.focus = Focus::Center;
        }
        self.refresh_git_on_focus();
        self.notify_terminal_assistance_focus();
    }

    fn show_keys(&mut self) {
        let kind = PaneKind::Placeholder("keys".into());
        if self.focused_kind() == kind {
            // Preserve the live filter and scroll position on a repeated shortcut.
            return;
        }
        let context = crate::panes::keys::context_lines(self);
        let mut lines = vec![t!("Global shortcuts")];
        let prefix = crate::key_prefix::binding(&self.keymap, self.focused_kind().context());
        if let Some(key) = prefix {
            lines.push(t!(
                "{key} then a key for Alt, ↑/↓ for PgUp/PgDn, [/] for tabs. Esc cancels.",
                key
            ));
        }
        for (command, label) in [
            ("goto.file", t!("Search everywhere")),
            ("palette.open", t!("Actions")),
            #[cfg(feature = "desktop")]
            (
                "screen.capture",
                t!("Screenshot, scrolling capture and OCR"),
            ),
            #[cfg(feature = "desktop")]
            ("desktop.background", t!("Workspace background")),
            ("keys.show", t!("Shortcuts")),
            ("sync.now", t!("Sync now")),
        ] {
            let chord = self.chord_of(command);
            if !chord.is_empty() {
                lines.push(format!("{chord:<16} {label}"));
            }
        }
        lines.push(String::new());
        lines.extend(crate::panes::keys::common_lines());
        for (topic, bindings) in self.keymap.grouped_bindings() {
            if bindings.iter().all(|b| b.command.as_str() == "pane.key") {
                continue;
            }
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.push(robotou_core::i18n::tr(topic).to_string());
            for b in bindings {
                if b.command.as_str() == "pane.key" {
                    continue;
                }
                let mut command = b.command.0.clone();
                for arg in &b.args {
                    command.push(' ');
                    command.push_str(arg);
                }
                let when = b
                    .when
                    .as_ref()
                    .map(|w| format!("  [{}]", w.0))
                    .unwrap_or_default();
                let key = crate::key_prefix::label(b.chord, prefix);
                lines.push(format!("{key:<22} {command}{when}"));
            }
        }
        lines.push(String::new());
        lines.push(t!(
            "Mouse: click, wheel and drag work. Shift+drag selects text in most terminals."
        ));
        let existing = self
            .ws
            .active_tab()
            .layout
            .pane_ids()
            .into_iter()
            .find(|id| self.panes.get(id).is_some_and(|pane| pane.kind() == kind));
        let id = existing.unwrap_or_else(|| self.ws.alloc_pane_id());
        if existing.is_none() {
            let tab = self.ws.active_tab_mut();
            if !tab.layout.split(tab.focus, SplitDir::Right, id) {
                return;
            }
        }
        self.panes.insert(
            id,
            make_pane(
                &kind,
                &serde_json::json!({
                    "lines": lines, "current": context
                }),
            ),
        );
        self.focus_pane(id);
    }
}

fn new_dock(
    ws: &mut Workspace,
    panes: &mut HashMap<PaneId, Box<dyn Pane>>,
    kind: DockKind,
    state: &Value,
) -> PaneId {
    let id = ws.alloc_pane_id();
    panes.insert(id, make_pane(&kind.pane_kind(), state));
    id
}

fn grow(value: u16, by: i32, lo: u16, hi: u16) -> u16 {
    (i32::from(value) + by).clamp(i32::from(lo), i32::from(hi)) as u16
}

fn parse_direction(text: Option<&str>) -> anyhow::Result<Direction> {
    match text {
        Some("left") => Ok(Direction::Left),
        Some("right") => Ok(Direction::Right),
        Some("up") => Ok(Direction::Up),
        Some("down") => Ok(Direction::Down),
        _ => bail!(t!("usage: pane.resize left|right|up|down")),
    }
}

/// Every command with its title and slash name. Commands with arguments say so in the title.
fn build_registry() -> CommandRegistry {
    let mut r = CommandRegistry::new();
    let specs = [
        CommandSpec::new("tab.next", "Next tab").hint(),
        CommandSpec::new("tab.prev", "Previous tab").hint(),
        CommandSpec::new("tab.goto", "Go to tab")
            .slash("tab")
            .args("<name>"),
        CommandSpec::new("pane.focus", "Focus pane by number"),
        CommandSpec::new("focus.left", "Focus left"),
        CommandSpec::new("focus.right", "Focus right"),
        CommandSpec::new("focus.up", "Focus up"),
        CommandSpec::new("focus.down", "Focus down"),
        CommandSpec::new("pane.split_right", "Split right").slash("vsplit"),
        CommandSpec::new("pane.split_down", "Split down").slash("split"),
        CommandSpec::new("pane.close", "Close pane").slash("pane close"),
        CommandSpec::new("pane.resize", "Resize pane"),
        CommandSpec::new("pane.zoom", "Zoom pane").slash("zoom"),
        CommandSpec::new("panel.toggle_files", "Toggle files panel").slash("files"),
        CommandSpec::new("panel.toggle_git", "Toggle git panel").slash("git"),
        CommandSpec::new(
            "panel.toggle_db",
            "Open or close the DB box: databases, tables and SQL consoles",
        )
        .slash("db"),
        CommandSpec::new(
            "sql.open_console",
            "SQL: open a console on a database: <path> [table]",
        ),
        CommandSpec::new("panel.toggle_terminal", "Toggle terminal panel").slash("term"),
        CommandSpec::new("panel.toggle_agent", "Toggle agent panel").slash("agent"),
        CommandSpec::new("panel.hide_all", "Hide all panels (again brings them back)")
            .slash("panels"),
        CommandSpec::new("agent.ask", "Ask the agent")
            .slash("ask")
            .args("<text>"),
        CommandSpec::new("agent.add_files", "Add selected files to Agent draft"),
        CommandSpec::new("agent.add_diff", "Add diff or selection to Agent draft"),
        CommandSpec::new("agent.add_selection", "Add editor selection to Agent draft"),
        CommandSpec::new("agent.new_chat", "New agent chat")
            .slash("agent new")
            .args("[provider]"),
        CommandSpec::new("agent.remote_on", "Allow remote access for this chat")
            .slash("agent remote-on"),
        CommandSpec::new("agent.remote_off", "Disable remote access for this chat")
            .slash("agent remote-off"),
        CommandSpec::new("agent.auto", "Auto-run shell commands…").slash("agent auto"),
        CommandSpec::new("agent.manual", "Review tools manually").slash("agent manual"),
        CommandSpec::new("agent.full", "Allow all tools…").slash("agent full"),
        CommandSpec::new("agent.permissions", "Tool permissions…")
            .slash("agent permissions")
            .args("[mode]"),
        CommandSpec::new("agent.actions", "Agent actions…")
            .slash("agent actions")
            .args("[action]"),
        CommandSpec::new("agent.context", "Add context…")
            .slash("agent context")
            .args("[source]"),
        CommandSpec::new("agent.add_editor", "Attach current file"),
        CommandSpec::new("agent.choose_effort", "Reasoning effort…"),
        CommandSpec::new("agent.local", "Agent: run commands locally")
            .slash("agent local")
            .args("[folder]"),
        CommandSpec::new("agent.workspace", "Agent: run commands in the workspace")
            .slash("agent workspace")
            .args("[session]"),
        CommandSpec::new("agent.chats", "All chats…")
            .slash("agent chats")
            .args("[chat]"),
        CommandSpec::new("agent.provider", "Agent: set provider")
            .slash("agent provider")
            .args("<name>"),
        CommandSpec::new("agent.model", "Agent: set model")
            .slash("agent model")
            .args("<id>"),
        CommandSpec::new("agent.effort", "Agent: set effort")
            .slash("agent effort")
            .args("<low|medium|high|xhigh|max>"),
        CommandSpec::new("agent.cancel", "Agent: stop reply"),
        CommandSpec::new("agent.cycle_provider", "Agent: next provider"),
        CommandSpec::new("agent.choose_model", "Switch model…"),
        CommandSpec::new("agent.copy", "Agent: copy selection or last reply").slash("agent copy"),
        CommandSpec::new("agent.copy_chat", "Copy chat").slash("agent copy chat"),
        CommandSpec::new("agent.history", "Agent: review workspace file changes")
            .slash("agent history"),
        CommandSpec::new("agent.log", "Agent: action log of this chat").slash("agent log"),
        CommandSpec::new("agent.compare", "Agent: same task on every provider")
            .slash("agent compare")
            .args("<task>"),
        CommandSpec::new("browser.open", "Browser: open URL")
            .slash("web go")
            .args("<url>"),
        CommandSpec::new("browser.search", "Browser: search the web")
            .slash("web")
            .args("<query>"),
        CommandSpec::new("browser.new_tab", "Browser: new page tab"),
        CommandSpec::new("browser.back", "Browser: back"),
        CommandSpec::new("browser.forward", "Browser: forward"),
        CommandSpec::new("browser.reload", "Browser: reload"),
        CommandSpec::new("browser.home", "Browser: home page"),
        CommandSpec::new("browser.copy_url", "Browser: copy URL"),
        CommandSpec::new("browser.focus_address", "Browser: focus address bar"),
        CommandSpec::new("stack.new", "New editor as a tab of the focused pane").slash("stack new"),
        CommandSpec::new("stack.next", "Next tab of the pane stack").slash("stack next"),
        CommandSpec::new("stack.prev", "Previous tab of the pane stack").slash("stack prev"),
        CommandSpec::new("subtab.prev", "Previous sub-tab").slash("subtab prev"),
        CommandSpec::new("subtab.next", "Next sub-tab").slash("subtab next"),
        CommandSpec::new("subtab.new", "New sub-tab").slash("subtab new"),
        CommandSpec::new("subtab.close", "Close sub-tab").slash("subtab close"),
        CommandSpec::new("pane.send_esc", "Send Esc to pane"),
        CommandSpec::new("term.new", "New terminal session").slash("term new"),
        CommandSpec::new("term.rename", "Rename terminal session")
            .slash("term rename")
            .args("<name>"),
        CommandSpec::new("term.run", "Run command in terminal")
            .slash("term run")
            .args("<command>"),
        CommandSpec::new("term.clear", "Clear the terminal and its scrollback").slash("term clear"),
        CommandSpec::new("term.suggestions", "Toggle terminal suggestions"),
        CommandSpec::new("term.history_clear", "Clear terminal command history").args("[all]"),
        CommandSpec::new("term.next", "Next terminal session").slash("term next"),
        CommandSpec::new("term.prev", "Previous terminal session").slash("term prev"),
        CommandSpec::new("term.close", "Close terminal session").slash("term close"),
        CommandSpec::new("term.scroll_bottom", "Terminal: scroll to bottom"),
        CommandSpec::new("file.open_prompt", "Open file…"),
        CommandSpec::new("editor.open", "Open file")
            .slash("open")
            .args("<path>"),
        CommandSpec::new("file.preview", "Preview file as text")
            .slash("file preview")
            .args("[path]"),
        CommandSpec::new(
            "file.preview_follow",
            "Toggle preview following file selection",
        )
        .slash("file preview_follow"),
        #[cfg(feature = "desktop")]
        CommandSpec::new("file.edit_markdown", "Edit Markdown visually")
            .slash("file edit_markdown"),
        CommandSpec::new("file.edit_source", "Edit source").slash("file edit_source"),
        CommandSpec::new("file.preview_image", "Preview image in terminal")
            .slash("file preview_image")
            .args("[path]"),
        CommandSpec::new("file.preview_rich", "Preview in workspace")
            .slash("file preview_rich")
            .args("[path]"),
        #[cfg(all(feature = "desktop", target_os = "linux"))]
        CommandSpec::new("file.stream", "Open media stream…").slash("file stream"),
        CommandSpec::new("file.preview_window", "Preview in editor")
            .slash("file preview_window")
            .args("[path]"),
        CommandSpec::new("file.preview_web", "Preview in web view")
            .slash("file preview_web")
            .args("[path]"),
        CommandSpec::new("file.open_outside", "Open file in the desktop program")
            .slash("file open_outside")
            .args("[path]"),
        CommandSpec::new("editor.next_tab", "Editor: next tab"),
        CommandSpec::new("editor.prev_tab", "Editor: previous tab"),
        CommandSpec::new("editor.file_tabs", "File tabs…").slash("editor tabs"),
        CommandSpec::new("editor.close_tab", "Editor: close tab").slash("editor close"),
        CommandSpec::new("goto.file", "Search everywhere: files, recent, actions"),
        CommandSpec::new("project.find", "Find a text in the project's files")
            .slash("project find")
            .args("[--regex] <text>"),
        CommandSpec::new("project.replace", "Replace in files")
            .slash("project replace")
            .args("[--regex] <text> --with <new text>"),
        CommandSpec::new("notebook.kernel", "Choose notebook kernel").slash("notebook kernel"),
        CommandSpec::new("notebook.jx", "Use JX kernel").slash("notebook jx"),
        CommandSpec::new("notebook.python", "Use Python kernel").slash("notebook python"),
        CommandSpec::new("notebook.node", "Use Node.js kernel").slash("notebook node"),
        CommandSpec::new("notebook.run", "Run cell").slash("notebook run"),
        CommandSpec::new("notebook.all", "Run all cells").slash("notebook all"),
        CommandSpec::new("notebook.stop", "Stop and reset kernel").slash("notebook stop"),
        CommandSpec::new("notebook.edit", "Edit cell").slash("notebook edit"),
        CommandSpec::new("notebook.code", "Insert code cell").slash("notebook code"),
        CommandSpec::new("notebook.markdown", "Insert Markdown cell").slash("notebook markdown"),
        CommandSpec::new("notebook.delete", "Delete cell").slash("notebook delete"),
        CommandSpec::new("notebook.clear", "Clear cell output").slash("notebook clear"),
        CommandSpec::new("notebook.source", "Notebook JSON").slash("notebook source"),
        CommandSpec::new("notebook.next", "Run cell and advance").slash("notebook next"),
        CommandSpec::new("editor.save", "Save file").slash("editor save"),
        CommandSpec::new("editor.save_new", "Save untitled file…")
            .slash("editor save-new")
            .args("<filename>"),
        CommandSpec::new("editor.overwrite", "Save file over changes made on disk")
            .slash("editor overwrite"),
        CommandSpec::new("editor.revert", "Take the file as it is on disk").slash("editor revert"),
        CommandSpec::new("editor.undo", "Undo"),
        CommandSpec::new("editor.redo", "Redo"),
        CommandSpec::new("editor.duplicate_line", "Duplicate line"),
        CommandSpec::new("editor.toggle_comment", "Toggle comment"),
        CommandSpec::new("editor.cursor_next_match", "Add cursor at next match"),
        CommandSpec::new("editor.cursor_remove_last", "Remove last cursor"),
        CommandSpec::new("editor.cursor_all_matches", "Add cursors at all matches"),
        CommandSpec::new("editor.cursor_above", "Add cursor above"),
        CommandSpec::new("editor.cursor_below", "Add cursor below"),
        CommandSpec::new("editor.find", "Find in file")
            .slash("editor find")
            .args("[text]"),
        CommandSpec::new("editor.replace", "Replace in file"),
        CommandSpec::new("editor.find_next", "Find next"),
        CommandSpec::new("editor.find_prev", "Find previous"),
        CommandSpec::new("editor.goto_line", "Go to line").slash("editor go"),
        CommandSpec::new("files.refresh", "Refresh file tree"),
        CommandSpec::new("files.copy", "Copy").slash("files copy"),
        CommandSpec::new("files.cut", "Cut").slash("files cut"),
        CommandSpec::new("files.paste", "Paste").slash("files paste"),
        CommandSpec::new("files.copy_path", "Copy path")
            .slash("files copy_path")
            .args("[absolute|relative|name|stem|parent|shell|ssh]"),
        CommandSpec::new("files.properties", "Properties").slash("files properties"),
        CommandSpec::new("files.toggle_dotfiles", "Show or hide dotfiles").slash("files dotfiles"),
        CommandSpec::new("files.collapse_all", "Collapse all folders").slash("files collapse"),
        CommandSpec::new(
            "files.toggle_hidden",
            "Files: show or hide hidden files (what .gitignore leaves out)",
        )
        .slash("files hidden"),
        CommandSpec::new(
            "files.upload",
            "Files: upload a local file or folder into the selected folder",
        )
        .slash("files upload")
        .args("[--overwrite] <local file-or-folder>"),
        CommandSpec::new("files.new_file", "Files: new file")
            .slash("files new_file")
            .args("<path>"),
        CommandSpec::new("files.new_folder", "Files: new folder")
            .slash("files new_folder")
            .args("<path>"),
        CommandSpec::new("files.rename", "Files: rename a file or folder")
            .slash("files rename")
            .args("<path> --to <name>"),
        CommandSpec::new(
            "files.move",
            "Files: move a file or folder into another folder",
        )
        .slash("files move")
        .args("<path> --into <folder>"),
        CommandSpec::new("files.new_file_prompt", "Files: new file…"),
        CommandSpec::new("files.new_folder_prompt", "Files: new folder…"),
        CommandSpec::new("files.rename_prompt", "Files: rename the selected entry…"),
        CommandSpec::new("files.move_prompt", "Files: move the selected entry…"),
        CommandSpec::new("files.delete", "Files: delete the selected entry (twice)")
            .slash("files delete"),
        CommandSpec::new(
            "files.download",
            "Files: download the selected file or folder",
        )
        .slash("files download")
        .args("[--overwrite] [local path]"),
        CommandSpec::new("palette.open", "Actions"),
        CommandSpec::new("context.open", "Right-click menu of the focused pane"),
        CommandSpec::new("remote.open", "Remote: open a host folder as the workspace")
            .slash("remote open")
            .args("[profile id or alias] [root]"),
        CommandSpec::new("remote.close", "Remote: back to the local workspace")
            .slash("remote close"),
        CommandSpec::new(
            "workspace.pick",
            "Workspaces: open a folder, a host, a recent workspace or a session",
        )
        .slash("workspaces"),
        CommandSpec::new(
            "changes.show",
            "Changes: what you changed in this file (or everywhere) since the last commit",
        )
        .slash("changes"),
        CommandSpec::new("workspace.open", "Workspaces: open a local folder")
            .slash("workspace open")
            .args("<folder>"),
        CommandSpec::new("workspace.open_local_prompt", "Open local folder…"),
        CommandSpec::new(
            "remote.terminal",
            "Remote: a terminal on the host (kept by its server)",
        )
        .slash("remote terminal"),
        CommandSpec::new("remote.layout_history", "Remote: editor layout history")
            .slash("remote layout-history"),
        CommandSpec::new("remote.layout_save", "Remote: save editor layout on host")
            .slash("remote layout-save"),
        CommandSpec::new(
            "remote.layout_restore",
            "Remote: restore editor layout from host",
        )
        .slash("remote layout-restore"),
        CommandSpec::new("remote.push", "Remote: send unsent files to the host")
            .slash("remote push"),
        CommandSpec::new(
            "remote.overwrite",
            "Remote: replace the host's file with this one",
        )
        .slash("remote overwrite"),
        CommandSpec::new(
            "remote.revert",
            "Remote: take the host's file instead of this one",
        )
        .slash("remote revert"),
        CommandSpec::new("remote.diff", "Remote: compare this file with the host's")
            .slash("remote diff"),
        CommandSpec::new("remote.forward", "Remote: forward a local port to the host")
            .slash("remote forward")
            .args("<port | local:remote | local:host:remote>"),
        CommandSpec::new("remote.unforward", "Remote: stop forwarding a port")
            .slash("remote unforward")
            .args("<local port>"),
        CommandSpec::new("remote.forwards", "Remote: list port forwards").slash("remote forwards"),
        CommandSpec::new(
            "remote.server_install",
            "Remote: install the robotou server on the host, to keep its terminals",
        )
        .slash("remote server install")
        .args("[--from <archive> | --lsp rust,python]"),
        CommandSpec::new(
            "remote.server_remove",
            "Remote: remove the robotou server from the host",
        )
        .slash("remote server remove"),
        CommandSpec::new("ssh.connect", "SSH: connect to a host")
            .slash("ssh connect")
            .args("[alias or user@host]"),
        CommandSpec::new("ssh.disconnect", "SSH: disconnect").slash("ssh disconnect"),
        CommandSpec::new("ssh.status", "SSH: connection status").slash("ssh status"),
        #[cfg(target_os = "linux")]
        CommandSpec::new("ssh.route", "SSH network interfaces…")
            .slash("ssh route")
            .args("[auto | system | use <interface>…]"),
        CommandSpec::new("plugins.list", "Plugins: list").slash("plugin list"),
        CommandSpec::new("plugins.builtin", "Plugins: manage built-in plugins")
            .slash("plugin builtin"),
        CommandSpec::new("plugins.enable", "Plugins: enable one")
            .slash("plugin enable")
            .args("<name>"),
        CommandSpec::new("plugins.disable", "Plugins: disable one")
            .slash("plugin disable")
            .args("<name>"),
        CommandSpec::new("plugins.test_mcp", "MCP: test a server of config.toml")
            .slash("mcp test")
            .args("<name>"),
        CommandSpec::new("plugins.reload", "Plugins: read again, restart")
            .slash("plugin reload")
            .args("[name]"),
        CommandSpec::new("plugins.picked", "Plugins: answer a plugin's question")
            .slash("plugin pick")
            .args("<choice>"),
        CommandSpec::new("session.save", "Save session")
            .slash("session save")
            .args("[session]"),
        #[cfg(any(target_os = "linux", windows))]
        CommandSpec::new("session.popout", "Show workspace in a separate window")
            .slash("session popout"),
        CommandSpec::new("session.manage", "Manage sessions…").slash("session manage"),
        #[cfg(target_os = "linux")]
        CommandSpec::new("session.connections", "Connection center").slash("session connections"),
        #[cfg(target_os = "linux")]
        CommandSpec::new("ssh.redial", "Reconnect SSH…").slash("ssh reconnect"),
        CommandSpec::new("session.running", "Running sessions").slash("session running"),
        CommandSpec::new("session.activity", "Workspace activity").slash("session activity"),
        #[cfg(any(target_os = "linux", windows))]
        CommandSpec::new("session.recover", "Recover editor drafts…").slash("session recover"),
        #[cfg(any(target_os = "linux", windows))]
        CommandSpec::new("session.discard_drafts", "Discard saved drafts…")
            .slash("session discard-drafts"),
        CommandSpec::new("session.next", "Next workspace").slash("session next"),
        CommandSpec::new("session.prev", "Previous workspace").slash("session prev"),
        CommandSpec::new("session.load", "Load session")
            .slash("session load")
            .args("<session>"),
        CommandSpec::new("session.new", "New session")
            .slash("session new")
            .args("<session>"),
        CommandSpec::new("session.rename", "Rename session")
            .slash("session rename")
            .args("<old> <new>"),
        CommandSpec::new("session.delete", "Delete session")
            .slash("session delete")
            .args("<session>"),
        CommandSpec::new("workspace.prune", "Workspaces: remove missing folders")
            .slash("workspace prune"),
        CommandSpec::new(
            "remote.ports",
            "Remote: ports on the host — forward one here, or stop a forward",
        )
        .slash("ports"),
        CommandSpec::new("remote.usb", "USB mapping: inspect local devices").slash("usb"),
        CommandSpec::new("remote.usb.list", "List local USB devices").slash("remote usb list"),
        CommandSpec::new("sessions.open", "Session manager").slash("sessions"),
        CommandSpec::new("sessions.host", "Add from host").slash("sessions host"),
        CommandSpec::new("sessions.host_new", "New session on host…").slash("sessions new-host"),
        CommandSpec::new("sessions.devices", "Telnet / Serial").slash("sessions devices"),
        CommandSpec::new("sessions.telnet", "New Telnet session")
            .slash("telnet")
            .args("[host [port]]"),
        CommandSpec::new("sessions.serial", "New serial session")
            .slash("serial")
            .args("[device [baud]]"),
        CommandSpec::new("sessions.job_rename", "Sessions: rename a kept job")
            .slash("sessions rename")
            .args("<job> <name>"),
        CommandSpec::new("launcher.toggle", "Top row: open or close a launcher's box")
            .args("<otp|db|mail|settings>"),
        CommandSpec::new("modal.close", "Close the open box"),
        CommandSpec::new(
            "vault.forget",
            "2FA and mail: forget the passphrase remembered in the system's credential store",
        ),
        CommandSpec::new("app.quit", "Quit").slash("quit"),
        CommandSpec::new(
            "app.detach",
            "Detach: quit, leaving its terminals running (robotou resumes them)",
        )
        .slash("detach"),
        #[cfg(feature = "desktop")]
        CommandSpec::new("desktop.background", "Workspace background"),
        #[cfg(feature = "desktop")]
        CommandSpec::new("screen.capture", "Screenshot, scrolling capture and OCR")
            .slash("screenshot"),
        #[cfg(feature = "desktop")]
        CommandSpec::new("screen.otp_clipboard", "OTP from clipboard image").slash("otp clipboard"),
        #[cfg(feature = "desktop")]
        CommandSpec::new("screen.otp_file", "OTP from screenshot file").slash("otp image"),
        CommandSpec::new("keys.show", "Show all keys").slash("keys"),
        CommandSpec::new("git.commit", "Git commit")
            .slash("git commit")
            .args("<message>"),
        CommandSpec::new("git.push", "Git push").slash("git push"),
        CommandSpec::new("git.refresh", "Refresh git panel"),
        CommandSpec::new("editor.hover", "Show documentation"),
        CommandSpec::new("editor.open_url", "Open URL under cursor in browser"),
        CommandSpec::new("lsp.goto_definition", "Go to definition").slash("editor definition"),
        CommandSpec::new("lsp.references", "Find usages").slash("editor usages"),
        CommandSpec::new("nav.back", "Navigate back"),
        CommandSpec::new("nav.forward", "Navigate forward"),
        CommandSpec::new("problems.open", "Show problems").slash("problems"),
        CommandSpec::new("sync.settings", "Automatic sync settings"),
        CommandSpec::new("sync.calendar_setup", "Set up Outlook Calendar sync"),
        CommandSpec::new("sync.center", "Sync center").slash("sync center"),
        CommandSpec::new("sync.now", "Sync selected modules now"),
        CommandSpec::new("sync.retry", "Retry failed sync modules"),
        CommandSpec::new("sync.history", "Sync history"),
        CommandSpec::new("help.sponsor", "Sponsor Robotou").slash("sponsor"),
        CommandSpec::new("messages.show", "Show the last messages").slash("messages"),
        CommandSpec::new("messages.pending", "Pending notifications"),
        CommandSpec::new(
            "messages.dismiss",
            "Dismiss the selected or first notification",
        ),
        CommandSpec::new("messages.clear", "Clear all notifications and history")
            .slash("messages clear"),
        CommandSpec::new(
            "menu.bar",
            "Open a menu of the top row (0 File … 6 Sessions)",
        )
        .args("[number]"),
        CommandSpec::new("debug.start", "Debug: start a program")
            .slash("debug")
            .args("<program> [args…]"),
        CommandSpec::new("debug.open", "Debug: show the debug pane").slash("debug show"),
        CommandSpec::new("debug.continue", "Debug: continue (or start again)"),
        CommandSpec::new("debug.stop", "Debug: stop").slash("debug stop"),
        CommandSpec::new("debug.pause", "Debug: pause").slash("debug pause"),
        CommandSpec::new("debug.step_over", "Debug: step over"),
        CommandSpec::new("debug.step_in", "Debug: step into"),
        CommandSpec::new("debug.step_out", "Debug: step out"),
        CommandSpec::new("debug.toggle_breakpoint", "Debug: toggle breakpoint"),
        CommandSpec::new("problems.next", "Next problem"),
        CommandSpec::new("problems.prev", "Previous problem"),
        CommandSpec::new("lsp.status", "Language servers").slash("lsp"),
        CommandSpec::new("lsp.manage", "Manage language servers").slash("lsp manage"),
        CommandSpec::new("lsp.project", "Project language server downloads").slash("lsp project"),
        CommandSpec::new("jobs.list", "Jobs running: progress, stop one").slash("jobs"),
        CommandSpec::new(
            "git.history",
            "Git history: the commit graph, a commit's files and their diffs",
        )
        .slash("git history"),
        CommandSpec::new("app.update", "Check for updates: what changed, update now")
            .slash("update"),
        CommandSpec::new("editor.complete", "Complete"),
        CommandSpec::new("editor.signature_help", "Signature help").slash("editor signature"),
        CommandSpec::new("lsp.rename", "Rename symbol")
            .slash("editor rename")
            .args("<new name>"),
        CommandSpec::new("lsp.format", "Format document").slash("editor format"),
        CommandSpec::new("lsp.code_action", "Code actions"),
    ];
    for spec in specs
        .into_iter()
        .chain(crate::panes::sql::commands())
        .chain(crate::panes::settings::commands())
        .chain(crate::addons::compatibility_command_specs())
    {
        r.register(spec);
    }
    for descriptor in crate::addons::descriptors() {
        for launcher in descriptor.launchers {
            let mut spec = CommandSpec::new(launcher.command, launcher.description);
            if let Some(slash) = launcher.slash {
                spec = spec.slash(slash);
            }
            r.register(spec);
        }
        for command in descriptor.commands {
            if matches!(
                command.target,
                robotou_addon_api::CommandTarget::PanelAction { .. }
            ) {
                continue;
            }
            let mut spec = CommandSpec::new(command.id, command.title);
            if let Some(args) = command.args {
                spec = spec.args(args);
            }
            if let Some(slash) = command.slash {
                spec = spec.slash(slash);
            }
            r.register(spec);
        }
    }
    r
}

pub(crate) use robotou_files::{database_name, is_sqlite};

/// Whether a change at `path` can change what the git panel shows: anything in the work tree,
/// and in `.git` a commit or a checkout (`HEAD`, `refs`, `packed-refs`), not git's own index,
/// which `git status` itself rewrites (following it would refresh for ever).
pub(crate) fn moves_git(path: &std::path::Path) -> bool {
    let mut parts = path.components().map(|c| c.as_os_str().to_string_lossy());
    if !parts.any(|c| c == ".git") {
        return true;
    }
    matches!(
        parts.next().as_deref(),
        Some("HEAD" | "refs" | "packed-refs" | "ORIG_HEAD" | "MERGE_HEAD")
    )
}

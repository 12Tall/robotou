//! The two-row status bar: clickable items as in an IDE.
//!
//! Row 1 (workspace & editor): mode badge (when not normal), place (local or remote host),
//! remote file sync status, git branch, problems, middle message or focused tab › pane, and
//! right-aligned jobs, editor cursor and language server status.
//!
//! Row 2 (target-host telemetry): minimal target host label on the left, and live CPU, memory,
//! disk I/O, network, remote RTT/quality (remote only) and battery (when present) on the right.

use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::MouseEvent;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use robotou_core::hitmap::contains;
use robotou_core::i18n::tr;
use robotou_core::{t, MenuItem, PaneKind, Severity};
use robotou_lsp::ServerState;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::context_menu::ContextMenu;
use crate::host_metrics::MetricSegment;
use crate::modes::Mode;

/// The messages kept for the message item's list.
pub const MESSAGES_KEPT: usize = 50;

/// How often the git item asks git again: on this machine, and on a host.
const GIT_EVERY: Duration = Duration::from_secs(5);
const GIT_EVERY_REMOTE: Duration = Duration::from_secs(30);

/// A clickable item of the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusItem {
    Place,
    Git,
    Problems,
    Message,
    Cursor,
    Language,
    Jobs,
    Sync,
    SyncRetry,
    SyncSetup,
    Keys,
    Metrics,
}

/// The branch and how far it is from its upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitBadge {
    pub branch: String,
    pub ahead: u32,
    pub behind: u32,
}

/// The git item's state: the last answer, and the question being asked in the background.
#[derive(Default)]
pub struct GitPoll {
    pub badge: Option<GitBadge>,
    asking: Option<Receiver<Option<GitBadge>>>,
    asked: Option<Instant>,
}

impl App {
    /// Asks git for the branch every few seconds in the background; returns whether the badge
    /// changed.
    pub(crate) fn poll_git_badge(&mut self) -> bool {
        if let Some(rx) = &self.git_badge.asking {
            match rx.try_recv() {
                Ok(badge) => {
                    self.git_badge.asking = None;
                    let changed = self.git_badge.badge != badge;
                    self.git_badge.badge = badge;
                    return changed;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return false,
                Err(_) => self.git_badge.asking = None,
            }
        }
        let every = if self.remote.workspace.is_some() {
            GIT_EVERY_REMOTE
        } else {
            GIT_EVERY
        };
        if self.git_badge.asked.is_some_and(|at| at.elapsed() < every) {
            return false;
        }
        self.git_badge.asked = Some(Instant::now());
        let git = self.project_git();
        let (tx, rx) = channel();
        // The search for the repository too: it can have to start the server first.
        std::thread::spawn(move || {
            let badge = git.open().and_then(|repo| {
                let branch = repo.branch()?;
                let (ahead, behind) = repo.ahead_behind().unwrap_or((0, 0));
                Some(GitBadge {
                    branch,
                    ahead,
                    behind,
                })
            });
            let _ = tx.send(badge);
        });
        self.git_badge.asking = Some(rx);
        false
    }

    /// Asks git again at the next tick (after a commit, a save, a change of workspace).
    pub(crate) fn refresh_git_badge(&mut self) {
        self.git_badge.asked = None;
    }

    /// Errors and warnings among the problems.
    pub(crate) fn problem_counts(&self) -> (usize, usize) {
        let mut counts = (0, 0);
        for item in self.problems.values().flatten() {
            match item.severity {
                Severity::Error => counts.0 += 1,
                Severity::Warning => counts.1 += 1,
                _ => {}
            }
        }
        counts
    }

    /// The language of the focused editor's file and its server's state, as shown.
    pub(crate) fn language_text(&self) -> Option<String> {
        let (language, state) = self.language_and_state()?;
        let mark = match state {
            Some(ServerState::Running) => " ✓",
            Some(ServerState::Starting) => " ⟳",
            Some(ServerState::Failed(_)) => " ✗",
            Some(ServerState::Stopped) | None => "",
        };
        let name = if language == "jx" {
            if !self.lsp.enabled(&language) {
                format!("JX LSP · {}", tr("disabled"))
            } else if self.lsp.local_buffer_only(&language) {
                format!("JX LSP · {}", tr("current file only"))
            } else {
                "JX LSP".into()
            }
        } else {
            display_language(&language)
        };
        Some(format!("{name}{mark}"))
    }

    /// Focused editor's language id and current LSP server state (for status bar and tooltip).
    pub(crate) fn language_and_state(&self) -> Option<(String, Option<ServerState>)> {
        let pane = self.panes.get(&self.focused_id())?;
        if pane.kind() != PaneKind::Editor {
            return None;
        }
        let (path, _) = pane.location()?;
        let language = self.lsp.language_for_path(&path).unwrap_or("plain");
        let state = self.lsp.key_for_path(&path).and_then(|(lang, root)| {
            self.lsp
                .status()
                .iter()
                .find(|s| s.language == lang && s.root == root)
                .map(|s| s.state.clone())
        });
        Some((language.to_string(), state))
    }

    /// Opens an upward status-bar menu anchored above the status bar near column `anchor.0`.
    fn open_status_menu(
        &mut self,
        title: String,
        items: Vec<MenuItem>,
        dimmed: Vec<bool>,
        anchor: (u16, u16),
    ) {
        let status_top = crate::ui::regions(self.screen, self.hint_row()).status.y;
        let height = (items.len() as u16 + 2).min(self.screen.height);
        let y = status_top.saturating_sub(height);
        let mut menu = ContextMenu {
            items,
            at: (anchor.0, y),
            selected: 0,
            dimmed,
            question: Some(title),
            ..Default::default()
        };
        let area = menu.area(self.screen);
        menu.at = (area.x, area.y);
        self.mode = Mode::Context(menu);
    }

    /// A click on the status bar does what its item stands for. Returns whether there was one.
    pub(crate) fn click_status(&mut self, ev: MouseEvent) -> bool {
        let Some(item) = self
            .status_targets
            .iter()
            .find(|(rect, _)| contains(*rect, ev.column, ev.row))
            .map(|(_, item)| *item)
        else {
            return false;
        };
        self.run_status_item(item, (ev.column, ev.row));
        true
    }

    pub(crate) fn run_status_item(&mut self, item: StatusItem, at: (u16, u16)) {
        let entry = |label: String, command: &str| MenuItem {
            key: String::new(),
            label,
            command: command.into(),
        };
        match item {
            StatusItem::Place if self.remote.workspace.is_some() => {
                let items = vec![
                    entry(tr("Manage sessions…").to_string(), "workspace.pick"),
                    entry(tr("SSH: connection status").to_string(), "ssh.status"),
                    #[cfg(target_os = "linux")]
                    entry(tr("Connection center").to_string(), "session.connections"),
                    entry(tr("Ports: forward one here…").to_string(), "remote.ports"),
                    entry(tr("Terminal on the host").to_string(), "remote.terminal"),
                    entry(tr("Close remote workspace").to_string(), "remote.close"),
                ];
                self.open_status_menu(tr("Workspace").to_string(), items, Vec::new(), at);
            }
            StatusItem::Place => {
                let items = vec![
                    entry(tr("Manage sessions…").to_string(), "workspace.pick"),
                    entry(tr("Open remote workspace…").to_string(), "remote.open"),
                    entry(tr("Connect to SSH host…").to_string(), "ssh.connect"),
                    #[cfg(target_os = "linux")]
                    entry(tr("Connection center").to_string(), "session.connections"),
                ];
                self.open_status_menu(tr("Workspace").to_string(), items, Vec::new(), at);
            }
            StatusItem::Git => self.run_command("panel.toggle_git", Vec::new()),
            StatusItem::Problems => self.run_command("problems.open", Vec::new()),
            StatusItem::Message => {
                let now = Instant::now();
                let mut items = Vec::new();
                let mut dimmed = Vec::new();
                let mut pending: Vec<_> = self.notices.active.iter().collect();
                pending.sort_by_key(|n| (!n.important, std::cmp::Reverse(n.occurred_at)));
                for notice in pending {
                    let ago = now.saturating_duration_since(notice.occurred_at).as_secs();
                    let when = if ago < 60 {
                        t!("{n}s ago", n = ago)
                    } else {
                        t!("{n} min ago", n = ago / 60)
                    };
                    let single = notice.text.replace('\n', " ⏎ ");
                    let icon = if notice.important { "!" } else { "i" };
                    // Even an absolute path must leave room for the actual problem.
                    let origin = cut_to(&notice.source.replace(['\r', '\n'], " "), 22);
                    let text = cut_to(&single, 49 - origin.width());
                    let label = format!("{icon} #{}  {origin} — {text}  {when}", notice.id);
                    items.push(entry(label, &format!("messages.open {}", notice.id)));
                    dimmed.push(false);
                }
                if items.is_empty() {
                    items.push(entry(tr("No messages yet.").to_string(), ""));
                    dimmed.push(true);
                }
                items.push(entry(
                    tr("Open full messages…").to_string(),
                    "messages.show",
                ));
                dimmed.push(false);
                items.push(entry(
                    tr("Pending notifications").to_string(),
                    "messages.pending",
                ));
                dimmed.push(false);
                if !self.notices.active.is_empty() {
                    items.push(entry(
                        tr("Dismiss the first notification").to_string(),
                        "messages.dismiss",
                    ));
                    dimmed.push(false);
                }
                if self.notices.history().next().is_some() {
                    items.push(entry(
                        tr("Clear all notifications and history").to_string(),
                        "messages.clear",
                    ));
                    dimmed.push(false);
                }
                self.open_status_menu(tr("Notifications").to_string(), items, dimmed, at);
            }
            StatusItem::Cursor => self.open_palette(":"),
            StatusItem::Language => {
                let can_restart = self
                    .panes
                    .get(&self.focused_id())
                    .filter(|p| p.kind() == PaneKind::Editor)
                    .and_then(|p| p.location())
                    .and_then(|(path, _)| self.lsp.key_for_path(&path))
                    .is_some();
                let mut items = vec![
                    entry(tr("Manage language servers").to_string(), "lsp.manage"),
                    entry(tr("Show language server status").to_string(), "lsp.status"),
                    entry(
                        tr("Restart language server").to_string(),
                        "lsp.status restart",
                    ),
                ];
                let mut dimmed = vec![false, false, !can_restart];
                if self
                    .language_and_state()
                    .is_some_and(|(language, _)| language == "jx")
                {
                    items.insert(0, entry(tr("Complete").to_string(), "editor.complete"));
                    dimmed.insert(0, !self.lsp.enabled("jx"));
                }
                self.open_status_menu(tr("Language server").to_string(), items, dimmed, at);
            }
            StatusItem::Sync => self.run_command(
                if self.sync_view.running {
                    "sync.history"
                } else {
                    "sync.now"
                },
                Vec::new(),
            ),
            StatusItem::Jobs => self.open_jobs(),
            StatusItem::SyncRetry => self.run_command("sync.retry", Vec::new()),
            StatusItem::SyncSetup => self.run_command("sync.settings", Vec::new()),
            StatusItem::Keys => self.run_command("keys.show", Vec::new()),
            StatusItem::Metrics => self.open_metrics_card(at),
        }
    }

    /// Pending notices first, followed by the most recently closed cards.
    pub(crate) fn show_messages(&mut self) {
        self.show_messages_at(None);
    }

    pub(crate) fn show_messages_at(&mut self, selected: Option<u64>) {
        let now = Instant::now();
        let items = self
            .notices
            .history()
            .map(|n| self.notification_row(n, now, false))
            .collect();
        self.display_notifications(items, selected, false);
        #[cfg(feature = "desktop")]
        if self.modal == Some(crate::app::Launcher::Messages) {
            self.notices.tray_seen_at = Some(now);
        }
    }

    pub(crate) fn notification_row(
        &self,
        notice: &crate::notices::Notice,
        now: Instant,
        all_sessions: bool,
    ) -> crate::notices::Row {
        let ago = now.saturating_duration_since(notice.occurred_at).as_secs();
        let when = if ago < 60 {
            t!("{n}s ago", n = ago)
        } else {
            t!("{n} min ago", n = ago / 60)
        };
        let state = match notice.closed_at {
            None => tr("Pending").to_string(),
            Some(at) => format!(
                "{} {}",
                tr("Dismissed"),
                t!("{n}s ago", n = now.saturating_duration_since(at).as_secs())
            ),
        };
        let severity = if notice.important {
            tr("Alert")
        } else {
            tr("Information")
        };
        let header = format!(
            "{} · {} · #{} · {when} · {state} · {}",
            tr(notice.module),
            severity,
            notice.id,
            notice.source
        );
        let session = if all_sessions {
            let title = if crate::workspaces::is_folder_session(&self.session_name) {
                crate::workspace_title(&self.workspace_place())
            } else {
                self.session_name.clone()
            };
            format!("{title} · ")
        } else {
            String::new()
        };
        crate::notices::Row {
            target: crate::notices::Target {
                session: self.desk.id,
                id: notice.id,
                occurred_at: notice.occurred_at,
            },
            pending: notice.closed_at.is_none(),
            text: format!("{session}{header}\n{}", notice.text),
        }
    }

    pub(crate) fn display_notifications(
        &mut self,
        items: Vec<crate::notices::Row>,
        selected: Option<u64>,
        all_sessions: bool,
    ) {
        let launcher = crate::app::Launcher::Messages;
        self.open_modal(launcher);
        if let Some(id) = self.modal_pane() {
            self.panes.insert(
                id,
                Box::new(crate::information::Info::messages(
                    items,
                    selected,
                    all_sessions,
                )),
            );
        }
    }
}

/// A language as people write it.
pub(crate) fn display_language(language: &str) -> String {
    match language {
        "jx" => "JX".into(),
        "rust" => "Rust".into(),
        "python" => "Python".into(),
        "typescript" => "TypeScript".into(),
        "javascript" => "JavaScript".into(),
        "c" => "C".into(),
        "cpp" => "C++".into(),
        "go" => "Go".into(),
        "toml" => "TOML".into(),
        "json" => "JSON".into(),
        "yaml" => "YAML".into(),
        "bash" => "Bash".into(),
        "markdown" => "Markdown".into(),
        "html" => "HTML".into(),
        "css" => "CSS".into(),
        "lua" => "Lua".into(),
        "java" => "Java".into(),
        "csharp" => "C#".into(),
        "dockerfile" => "Dockerfile".into(),
        "sql" => "SQL".into(),
        "zig" => "Zig".into(),
        "make" => "Makefile".into(),
        "cmake" => "CMake".into(),
        "plain" => tr("Plain text").to_string(),
        other => other.to_string(),
    }
}

/// One drawn piece of a status row.
struct Piece {
    text: String,
    style: Style,
    item: Option<StatusItem>,
}

impl Piece {
    fn width(&self) -> usize {
        self.text.width()
    }
}

/// `text` cut to `room` cells with `…`.
pub(crate) fn cut_to(text: &str, room: usize) -> String {
    if room == 0 {
        return String::new();
    }
    if text.width() <= room {
        return text.to_string();
    }
    let mut out = String::new();
    for c in text.chars() {
        if out.width() + unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) + 1 > room {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

/// Fits `pieces` in `room` cells: the first one too wide is cut with `…`, or left out when only a
/// stub of it would show, and the ones after it are left out with their separators.
fn clip_pieces(pieces: &mut Vec<Piece>, room: usize) {
    let mut used = 0;
    for at in 0..pieces.len() {
        let width = pieces[at].width();
        if used + width > room {
            let left = room - used;
            if at == 0 || left >= 4 {
                pieces[at].text = cut_to(&pieces[at].text, left);
                pieces.truncate(at + 1);
            } else {
                pieces.truncate(at);
            }
            break;
        }
        used += width;
    }
    while pieces.last().is_some_and(|piece| piece.text == "│") {
        pieces.pop();
    }
}

/// High-contrast hover style applied immediately when the pointer rests over any clickable item.
pub(crate) const HOVER_STYLE: Style = Style::new()
    .fg(Color::Black)
    .bg(Color::Cyan)
    .add_modifier(Modifier::BOLD);

/// Draws the status bar (Row 1 workspace/editor status, Row 2 target-host telemetry when
/// `area.height >= 2`). Returns every clickable item's screen rectangle.
pub fn render(frame: &mut Frame, area: Rect, app: &App) -> Vec<(Rect, StatusItem)> {
    if area.width == 0 || area.height == 0 {
        return Vec::new();
    }
    let hovered_at = matches!(app.mode, Mode::Normal)
        .then(|| app.hover.as_ref().map(|h| h.at))
        .flatten();

    let row1 = Rect::new(area.x, area.y, area.width, 1);
    let mut targets = render_row1(frame, row1, app, hovered_at);

    if area.height >= 2 {
        let row2 = Rect::new(area.x, area.y + 1, area.width, 1);
        render_row2(frame, row2, app, hovered_at, &mut targets);
    }

    targets
}

/// Row 1: workspace, mode, git, problems, notification count, focused tab › pane, jobs, cursor,
/// and language server state.
fn render_row1(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    hovered_at: Option<(u16, u16)>,
) -> Vec<(Rect, StatusItem)> {
    let bar = Style::default().fg(Color::Black).bg(Color::Gray);
    let strong = bar.add_modifier(Modifier::BOLD);
    let sep = || Piece {
        text: "│".into(),
        style: bar.fg(Color::DarkGray),
        item: None,
    };
    let now = Instant::now();

    // Left: the mode (only while one is open), the place, git, problems.
    let mut left: Vec<Piece> = Vec::new();
    if !matches!(app.mode, Mode::Normal) {
        left.push(Piece {
            text: format!(" {} ", tr(app.mode.label())),
            style: Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            item: None,
        });
    }
    let sync = &app.sync_view;
    if sync.running || sync.configured {
        let label = if let Some((done, total)) = sync.progress {
            format!("{} {done}/{total}", tr("Syncing"))
        } else if sync.running {
            tr("Syncing").to_owned()
        } else {
            tr("Sync now").to_owned()
        };
        left.push(Piece {
            text: format!(" ↻ {label} "),
            style: strong,
            item: Some(StatusItem::Sync),
        });
        let count = sync.failed_modules().count();
        if sync.progress.is_none() && count > 0 {
            left.push(Piece {
                text: format!(" {} ({count}) ", tr("Retry failed")),
                style: strong.bg(Color::Yellow),
                item: Some(StatusItem::SyncRetry),
            });
        }
    } else if crate::sync_hub::setup_field(&app.focused_kind()).is_some() {
        left.push(Piece {
            text: format!(" ↻ {} ", tr("Set up sync")),
            style: strong,
            item: Some(StatusItem::SyncSetup),
        });
    }
    let remote = app.remote.status(now);
    if let Some(text) = app.notices.badge() {
        left.push(Piece {
            text,
            style: strong.bg(Color::Yellow),
            item: Some(StatusItem::Message),
        });
    }
    let connection = remote.as_deref().map(|r| r.trim_start_matches("SSH "));
    let place = match (&app.remote.workspace, &connection) {
        (Some(ws), Some(status)) => {
            let compact = app.remote.connected_host().and_then(|(dest, caps)| {
                let family = caps.address_family()?;
                if dest != ws.destination
                    || app.remote.opening_outstanding()
                    || !app.remote.forwards.is_empty()
                {
                    return None;
                }
                let mut tail = format!(" · {family}");
                if let Some(name) = &caps.network.interface {
                    tail.push_str(&format!(" · {name}"));
                }
                let room = usize::from(area.width)
                    .saturating_sub(left.iter().map(Piece::width).sum::<usize>());
                if caps.network.ssh_route == robotou_remote::probe::SshRoute::Fallback && room >= 48
                {
                    tail.push_str(&format!(" · {}", tr("SSH fallback")));
                }
                let budget = (room * 2 / 3).saturating_sub(tail.width() + 4).max(3);
                Some(format!(" ⇄ {}{tail} ", cut_to(dest, budget)))
            });
            compact.unwrap_or_else(|| format!(" ⇄ {status} "))
        }
        (Some(ws), None) => format!(" ⇄ {} ", ws.destination),
        (None, Some(status)) => format!(" ⌂ {} · SSH {status} ", tr("local")),
        (None, None) => format!(" ⌂ {} ", tr("local")),
    };
    let place_width = place.width();
    left.push(Piece {
        text: place,
        style: bar,
        item: Some(StatusItem::Place),
    });
    if app.persist && !crate::workspaces::is_folder_session(&app.session_name) && area.width >= 24 {
        let budget = (area.width as usize / 4)
            .max(8)
            .min((area.width as usize).saturating_sub(place_width + 8));
        if budget >= 5 {
            let name = cut_to(&app.session_name, budget.saturating_sub(4));
            left.push(sep());
            left.push(Piece {
                text: format!(" ◆ {name} "),
                style: strong,
                item: None,
            });
        }
    }
    if let Some(files) = app.remote.files_status() {
        left.push(Piece {
            text: format!(" {files} "),
            style: bar,
            item: None,
        });
    }
    if let Some(badge) = &app.git_badge.badge {
        let mut text = format!("  {}", badge.branch);
        if badge.ahead > 0 {
            text.push_str(&format!(" ⇡{}", badge.ahead));
        }
        if badge.behind > 0 {
            text.push_str(&format!(" ⇣{}", badge.behind));
        }
        text.push(' ');
        left.push(sep());
        left.push(Piece {
            text,
            style: bar.fg(robotou_git::branch_color(&badge.branch)),
            item: Some(StatusItem::Git),
        });
    }
    let (errors, warnings) = app.problem_counts();
    if errors + warnings > 0 || area.width >= 48 {
        left.push(sep());
        left.push(Piece {
            text: format!(" ⊘ {errors}  ⚠ {warnings} "),
            style: if errors > 0 {
                bar.fg(Color::Red).add_modifier(Modifier::BOLD)
            } else {
                bar
            },
            item: Some(StatusItem::Problems),
        });
    }

    // Right: jobs, editor cursor, language.
    let focused = app.panes.get(&app.focused_id());
    let is_editor = focused.is_some_and(|p| p.kind() == PaneKind::Editor);
    let pane_status = focused.and_then(|p| p.status()).map(|s| tr(&s).to_string());
    let debug_waiting = app
        .debug
        .session
        .as_ref()
        .is_some_and(robotou_dap::Session::waiting);
    let mut right: Vec<Piece> = Vec::new();
    // The newest long job, first so it is the last to give way.
    if let Some(text) = crate::jobs::status_text(&app.job_views()) {
        right.push(sep());
        right.push(Piece {
            text: cut_to(&text, (area.width as usize * 2 / 3).max(12)),
            style: bar.fg(Color::Blue).add_modifier(Modifier::BOLD),
            item: Some(StatusItem::Jobs),
        });
    }
    if let (true, Some(status)) = (is_editor, &pane_status) {
        right.push(sep());
        right.push(Piece {
            text: format!(" {status} "),
            style: bar,
            item: Some(StatusItem::Cursor),
        });
    }
    if let Some(language) = app.language_text() {
        right.push(sep());
        right.push(Piece {
            text: format!(" {language} "),
            style: bar,
            item: Some(StatusItem::Language),
        });
    }

    // Keep the newest job ahead of the optional cursor and language items.
    let total = area.width as usize;
    let used: usize = left.iter().chain(&right).map(Piece::width).sum();
    let mut room = total.saturating_sub(used + 1);
    while room < 12
        && !right.is_empty()
        && right
            .last()
            .is_some_and(|p| p.item != Some(StatusItem::Jobs))
    {
        right.pop();
        right.pop();
        room = total.saturating_sub(left.iter().chain(&right).map(Piece::width).sum::<usize>() + 1);
    }
    // Still too wide: the left side gives way to the job, unless nothing useful would remain.
    let right_width: usize = right.iter().map(Piece::width).sum();
    if left.iter().map(Piece::width).sum::<usize>() + right_width > total {
        if total < right_width + 6 {
            right.clear();
            clip_pieces(&mut left, total);
        } else {
            clip_pieces(&mut left, total - right_width);
        }
    }
    let middle = {
        let tab = match app.modal {
            Some(launcher) => tr(launcher.word()).to_string(),
            None => app.ws.active_tab().name.clone(),
        };
        let title = focused.map(|p| p.status_title()).unwrap_or_default();
        let mut place = format!(" {tab} › {title}");
        if debug_waiting {
            place.push_str(" · ");
            place.push_str(tr("debug waiting"));
        } else if let (false, Some(status)) = (is_editor, &pane_status) {
            place.push_str(" · ");
            place.push_str(status);
        }
        Piece {
            text: cut_to(&place, room),
            style: strong,
            item: None,
        }
    };

    let mut spans = Vec::new();
    let mut targets = Vec::new();
    let mut x = area.x;
    let mut push = |piece: Piece, spans: &mut Vec<Span<'static>>, x: &mut u16| {
        let width = piece.width() as u16;
        let rect = Rect::new(*x, area.y, width, 1);
        let hovered =
            piece.item.is_some() && hovered_at.is_some_and(|(hx, hy)| contains(rect, hx, hy));
        if let Some(item) = piece.item {
            if width > 0 && *x < area.right() {
                let clipped = width.min(area.right().saturating_sub(*x));
                targets.push((Rect::new(*x, area.y, clipped, 1), item));
            }
        }
        let style = if hovered { HOVER_STYLE } else { piece.style };
        *x = x.saturating_add(width);
        spans.push(Span::styled(piece.text, style));
    };
    for piece in left {
        push(piece, &mut spans, &mut x);
    }
    push(middle, &mut spans, &mut x);
    let right_width: usize = right.iter().map(Piece::width).sum();
    let used = (x - area.x) as usize;
    let pad = total.saturating_sub(used + right_width);
    spans.push(Span::styled(" ".repeat(pad), bar));
    x = x.saturating_add(pad as u16);
    for piece in right {
        push(piece, &mut spans, &mut x);
    }
    frame.render_widget(Paragraph::new(Line::from(spans)).style(bar), area);
    targets
}

/// Computes total rendered cell width of metric segments including surrounding padding and ` · `
/// separators.
fn segments_width(segments: &[MetricSegment], compact: bool) -> usize {
    if segments.is_empty() {
        return 0;
    }
    let body: usize = segments
        .iter()
        .map(|s| {
            if compact {
                s.compact.as_deref().unwrap_or(&s.text).width()
            } else {
                s.text.width()
            }
        })
        .sum();
    2 + body + 3 * segments.len().saturating_sub(1)
}

/// Fits metric segments into `budget` cells, progressively dropping lower-priority segments and
/// switching compact forms so narrow terminals never overflow.
fn fit_segments(mut segments: Vec<MetricSegment>, budget: usize) -> (Vec<MetricSegment>, bool) {
    if segments.is_empty() || budget < 4 {
        return (Vec::new(), false);
    }
    let mut compact = false;
    // Drop I/O rates before compacting memory.
    for drop_prio in [8u8, 7u8] {
        if segments_width(&segments, compact) <= budget {
            return (segments, compact);
        }
        segments.retain(|s| s.priority != drop_prio);
    }
    if segments_width(&segments, compact) > budget {
        compact = true;
    }
    // Keep temperature and disk usage ahead of rates and full memory totals.
    for drop_prio in (1..=6).rev() {
        if segments_width(&segments, compact) <= budget {
            return (segments, compact);
        }
        segments.retain(|s| s.priority != drop_prio);
    }
    (segments, compact)
}

/// Row 2: distinct darker telemetry strip with minimal target-host label on the left and live
/// target-host metrics (`StatusItem::Metrics`) on the right.
fn render_row2(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    hovered_at: Option<(u16, u16)>,
    targets: &mut Vec<(Rect, StatusItem)>,
) {
    let bar2 = Style::default().fg(Color::Gray).bg(Color::Black);
    let sep_style = Style::default().fg(Color::DarkGray).bg(Color::Black);
    let total = area.width as usize;

    let is_remote = app.remote.workspace.is_some();
    let snap = app
        .metrics
        .snapshot
        .as_ref()
        .filter(|s| s.remote == is_remote);
    let duplicate_local = !is_remote
        && snap.and_then(|s| s.metrics.hostname.as_deref()).is_none()
        && targets.iter().any(|(_, item)| *item == StatusItem::Place);
    let mut left_text = if duplicate_local {
        String::new()
    } else if let Some(ws) = &app.remote.workspace {
        match snap.and_then(|s| s.metrics.hostname.as_deref()) {
            Some(host) if host != ws.destination => format!(" ⇄ {} ({host}) ", ws.destination),
            _ => format!(" ⇄ {} ", ws.destination),
        }
    } else {
        match snap.and_then(|s| s.metrics.hostname.as_deref()) {
            Some(host) => format!(" ⌂ {host} "),
            None => format!(" ⌂ {} ", tr("local")),
        }
    };

    let raw_segments = app.status_metric_segments(bar2);
    let full_seg_w = segments_width(&raw_segments, false);
    if !raw_segments.is_empty() && left_text.width() + 1 + full_seg_w > total {
        let room_for_left = total.saturating_sub(full_seg_w + 1);
        if room_for_left >= 6 {
            left_text = cut_to(&left_text, room_for_left);
        } else {
            left_text.clear();
        }
    } else if left_text.width() > total {
        left_text = cut_to(&left_text, total);
    }

    let metrics_budget =
        total.saturating_sub(left_text.width() + usize::from(!left_text.is_empty()));
    let (segments, compact) = fit_segments(raw_segments, metrics_budget);
    let metrics_w = segments_width(&segments, compact);

    // If left_text was cleared but segments shrank enough to fit a minimal left label, restore it.
    if !duplicate_local && left_text.is_empty() && metrics_w + 8 <= total {
        let short = if let Some(ws) = &app.remote.workspace {
            format!(" ⇄ {} ", ws.destination)
        } else {
            format!(" ⌂ {} ", tr("local"))
        };
        left_text = cut_to(&short, total.saturating_sub(metrics_w + 1));
    }

    // Never give up telemetry or a distinct host name to show a second local badge.
    if duplicate_local && metrics_w + 8 <= total {
        let key = app.chord_of("keys.show");
        let label = format!(" {key} {} ", tr("Shortcuts"));
        if !key.is_empty() && label.width() + metrics_w < total {
            left_text = label;
        }
    }
    let left_w = left_text.width();
    let pad = total.saturating_sub(left_w + metrics_w);

    let mut spans = Vec::new();
    if duplicate_local && left_w > 0 {
        let rect = Rect::new(area.x, area.y, left_w as u16, 1);
        targets.push((rect, StatusItem::Keys));
        let hovered = hovered_at.is_some_and(|(x, y)| contains(rect, x, y));
        spans.push(Span::styled(
            left_text,
            if hovered { HOVER_STYLE } else { bar2 },
        ));
    } else if !left_text.is_empty() {
        spans.push(Span::styled(left_text, bar2.fg(Color::DarkGray)));
    }
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), bar2));
    }

    if !segments.is_empty() && metrics_w > 0 {
        let mx = area.x.saturating_add((left_w + pad) as u16);
        let mw = (metrics_w as u16).min(area.right().saturating_sub(mx));
        let metrics_rect = Rect::new(mx, area.y, mw, 1);
        let hovered = hovered_at.is_some_and(|(hx, hy)| contains(metrics_rect, hx, hy));
        if mw > 0 {
            targets.push((metrics_rect, StatusItem::Metrics));
        }

        let edge_style = if hovered { HOVER_STYLE } else { bar2 };
        let mid_sep = if hovered { HOVER_STYLE } else { sep_style };
        spans.push(Span::styled(" ", edge_style));
        let mut column = mx + 1;
        for (i, seg) in segments.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" · ", mid_sep));
            }
            let text = if compact {
                seg.compact.as_deref().unwrap_or(&seg.text)
            } else {
                seg.text.as_str()
            };
            let style = if hovered { HOVER_STYLE } else { seg.style };
            if i > 0 {
                column += 3;
            }
            if let Some(icon) = ["♨", "▤"].into_iter().find(|s| text.starts_with(s)) {
                robotou_core::graphics::icon(
                    column,
                    area.y,
                    icon,
                    style.fg.unwrap_or(Color::White),
                );
            }
            column += text.width() as u16;
            spans.push(Span::styled(text.to_string(), style));
        }
        spans.push(Span::styled(" ", edge_style));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)).style(bar2), area);
}

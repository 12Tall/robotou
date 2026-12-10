//! The status row: clickable items as in an IDE. On the left where you are (local or the host),
//! the git branch, the problems and the focused tab and pane; in the middle the last message; on
//! the right the cursor and the file's language with its server's state.

use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::MouseEvent;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use robotou_core::i18n::tr;
use robotou_core::{t, MenuItem, PaneKind, Severity};
use robotou_lsp::ServerState;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::context_menu::ContextMenu;
use crate::modes::Mode;

/// The messages kept for the message item's list.
pub const MESSAGES_KEPT: usize = 50;

/// How often the git item asks git again: on this machine, and on a host.
const GIT_EVERY: Duration = Duration::from_secs(5);
const GIT_EVERY_REMOTE: Duration = Duration::from_secs(30);

/// A clickable item of the status row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusItem {
    Place,
    Git,
    Problems,
    Message,
    Cursor,
    Language,
    Jobs,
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

/// A message, and when it came.
pub type Message = (String, Instant);

impl App {
    /// Keeps `message` for the message list.
    pub(crate) fn remember_message(&mut self, message: &str) {
        if message.trim().is_empty() {
            return;
        }
        self.messages
            .push_back((message.to_string(), Instant::now()));
        while self.messages.len() > MESSAGES_KEPT {
            self.messages.pop_front();
        }
    }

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
    fn problem_counts(&self) -> (usize, usize) {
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
    fn language_text(&self) -> Option<String> {
        let pane = self.panes.get(&self.focused_id())?;
        if pane.kind() != PaneKind::Editor {
            return None;
        }
        let (path, _) = pane.location()?;
        let language = self.lsp.language_for_path(&path).unwrap_or("plain");
        let mark = match self.lsp.key_for_path(&path) {
            None => "",
            Some((language, root)) => self
                .lsp
                .status()
                .iter()
                .find(|s| s.language == language && s.root == root)
                .map_or("", |s| match s.state {
                    ServerState::Running => " ✓",
                    ServerState::Starting => " ⟳",
                    ServerState::Failed(_) => " ✗",
                    ServerState::Stopped => "",
                }),
        };
        Some(format!("{}{mark}", display_language(language)))
    }

    /// A click on the status row does what its item stands for. Returns whether there was one.
    pub(crate) fn click_status(&mut self, ev: MouseEvent) -> bool {
        let Some(item) = self
            .status_targets
            .iter()
            .find(|(rect, _)| {
                ev.column >= rect.x
                    && ev.column < rect.x + rect.width
                    && ev.row >= rect.y
                    && ev.row < rect.y + rect.height
            })
            .map(|(_, item)| *item)
        else {
            return false;
        };
        self.run_status_item(item, (ev.column, ev.row));
        true
    }

    pub(crate) fn run_status_item(&mut self, item: StatusItem, at: (u16, u16)) {
        match item {
            StatusItem::Place if self.remote.workspace.is_some() => {
                let entry = |label: &str, command: &str| MenuItem {
                    key: String::new(),
                    label: label.into(),
                    command: command.into(),
                };
                let items = vec![
                    entry("Ports: forward one here…", "remote.ports"),
                    entry("Terminal on the host", "remote.terminal"),
                    entry("Close remote workspace", "remote.close"),
                ];
                // Above the status row.
                let up = at.1.saturating_sub(items.len() as u16 + 3);
                self.mode = Mode::Context(ContextMenu {
                    items,
                    at: (at.0, up),
                    selected: 0,
                    ..Default::default()
                });
            }
            StatusItem::Place => self.run_command("workspace.pick", Vec::new()),
            StatusItem::Git => self.run_command("panel.toggle_git", Vec::new()),
            StatusItem::Problems => self.run_command("problems.open", Vec::new()),
            StatusItem::Message => self.run_command("messages.show", Vec::new()),
            StatusItem::Cursor => self.open_palette(":"),
            StatusItem::Language => self.run_command("lsp.status", Vec::new()),
            StatusItem::Jobs => self.open_jobs(),
        }
    }

    /// The last messages, newest first, in a scratch editor.
    pub(crate) fn show_messages(&mut self) {
        let now = Instant::now();
        let mut text = String::new();
        for (message, at) in self.messages.iter().rev() {
            let ago = now.saturating_duration_since(*at).as_secs();
            let when = if ago < 60 {
                t!("{n}s ago", n = ago)
            } else {
                t!("{n} min ago", n = ago / 60)
            };
            text.push_str(&format!(
                "{when:>10}  {}\n",
                message.replace('\n', "\n            ")
            ));
        }
        if text.is_empty() {
            text = format!("{}\n", tr("No messages yet."));
        }
        self.show_in_editor(
            "editor.open_scratch",
            vec![tr("messages").to_string(), String::new(), text],
        );
    }
}

/// A language as people write it.
fn display_language(language: &str) -> String {
    match language {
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

/// One drawn piece of the row.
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
fn cut_to(text: &str, room: usize) -> String {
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

/// Draws the status row. Returns whether the message was cut short (so it is shown in full
/// above) and where each item was drawn.
pub fn render(frame: &mut Frame, area: Rect, app: &App) -> (bool, Vec<(Rect, StatusItem)>) {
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
    let remote = app.remote.status(now);
    let message_shown = app
        .status
        .as_ref()
        .is_some_and(|(m, _)| remote.as_deref() != Some(m.as_str()));
    // While a message shows, the connection keeps only its first part, so the message fits.
    let connection = remote.as_deref().map(|r| {
        let r = r.trim_start_matches("SSH ");
        if message_shown {
            r.split(" · ").next().unwrap_or_default().to_string()
        } else {
            r.to_string()
        }
    });
    let place = match (&app.remote.workspace, &connection) {
        (Some(_), Some(status)) => format!(" ⇄ {status} "),
        (Some(ws), None) => format!(" ⇄ {} ", ws.destination),
        (None, Some(status)) => format!(" ⌂ {} · SSH {status} ", tr("local")),
        // While a message shows, `local` goes so the message has the room.
        (None, None) if message_shown => " ⌂ ".to_string(),
        (None, None) => format!(" ⌂ {} ", tr("local")),
    };
    left.push(Piece {
        text: place,
        style: bar,
        item: Some(StatusItem::Place),
    });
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
            style: bar,
            item: Some(StatusItem::Git),
        });
    }
    let (errors, warnings) = app.problem_counts();
    // No problems and a message: the counts give it their room.
    if errors + warnings > 0 || !message_shown {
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

    // Right: the cursor (the editor's own status: line, column, the problem under it) and the
    // language. Other panes' status goes after the title in the middle.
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

    // Middle: the message while it lasts, else the tab › pane (· its status).
    let message = app
        .status
        .as_ref()
        .map(|(m, _)| m.replace('\n', " ⏎ "))
        .filter(|m| remote.as_deref() != Some(m.as_str()));
    let mut cut = app.status.as_ref().is_some_and(|(m, _)| m.contains('\n'));
    let total = area.width as usize;
    let used: usize = left.iter().chain(&right).map(Piece::width).sum();
    // A notification gets the right side's room before it is truncated.
    let wanted = message.as_ref().map_or(12, |message| message.width() + 2);
    let mut room = total.saturating_sub(used + 1);
    while room < wanted && !right.is_empty() {
        right.pop();
        right.pop();
        room = total.saturating_sub(left.iter().chain(&right).map(Piece::width).sum::<usize>() + 1);
    }
    let middle = match message {
        Some(message) => {
            let shown = cut_to(&format!(" {message} "), room.max(1));
            cut |= shown.ends_with('…');
            Piece {
                text: shown,
                style: Style::default().fg(Color::Black).bg(Color::Yellow),
                item: Some(StatusItem::Message),
            }
        }
        None => {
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
                text: cut_to(&place, room.max(1)),
                style: strong,
                item: None,
            }
        }
    };

    let mut spans = Vec::new();
    let mut targets = Vec::new();
    let mut x = area.x;
    let mut push = |piece: Piece, spans: &mut Vec<Span<'static>>, x: &mut u16| {
        let width = piece.width() as u16;
        if let Some(item) = piece.item {
            targets.push((Rect::new(*x, area.y, width, 1), item));
        }
        *x = x.saturating_add(width);
        spans.push(Span::styled(piece.text, piece.style));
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
    (cut, targets)
}

/// The kept messages (for tests).
#[cfg(test)]
pub fn kept(app: &App) -> &std::collections::VecDeque<Message> {
    &app.messages
}

//! Tooltips: when the pointer rests on a toolbar button, a tab, a panel word, a divider, a hint
//! or a status item, a small box near it says what it is and what a click does, with the key
//! of its command. It goes when the pointer moves or a key or button is pressed.
//! `[ui] tooltips = false` turns them off.

use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use robotou_core::hitmap::{contains, Hit};
use robotou_core::i18n::tr;
use robotou_core::{t, Ctx, PaneId};
use robotou_lsp::ServerState;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::hintbar::HintAction;
use crate::modes::Mode;
use crate::statusbar::{cut_to, display_language, StatusItem};

/// How long the pointer rests before the tooltip shows.
pub const REST: Duration = Duration::from_millis(600);

/// How long it rests on a pane's cell before the pane is told ([`robotou_core::Pane::pointer_rest`]):
/// the editor then asks the language server about the word there.
pub const PANE_REST: Duration = Duration::from_millis(800);

/// Where the pointer is, since when, and the tooltip shown there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hover {
    pub at: (u16, u16),
    pub since: Instant,
    pub shown: Option<Vec<String>>,
    /// Whether the pane under it was told it rests there (once per place).
    pub asked: bool,
    /// That pane, to tell when the pointer leaves.
    pub rested: Option<PaneId>,
}

impl App {
    /// Which status-bar item is under `at`, if any.
    pub(crate) fn status_item_at(&self, at: (u16, u16)) -> Option<StatusItem> {
        self.status_targets
            .iter()
            .find(|(r, _)| contains(*r, at.0, at.1))
            .map(|(_, item)| *item)
    }

    /// The pointer moved to `at`: a tooltip shown goes, status-item hover highlight updates
    /// immediately, and a new tooltip may come after [`REST`].
    pub(crate) fn pointer_moved(&mut self, at: (u16, u16), now: Instant) {
        if self.hover.as_ref().is_some_and(|h| h.at == at) {
            return;
        }
        let prev_status = self.hover.as_ref().and_then(|h| self.status_item_at(h.at));
        let next_status = self.status_item_at(at);
        self.hide_tooltip();
        if prev_status != next_status {
            self.redraw = true;
        }
        self.hover = Some(Hover {
            at,
            since: now,
            shown: None,
            asked: false,
            rested: None,
        });
    }

    /// A key or a button: the tooltip goes until the pointer moves again.
    pub(crate) fn hide_tooltip(&mut self) {
        if let Some(hover) = self.hover.take() {
            self.redraw |= hover.shown.as_ref().is_some_and(|lines| !lines.is_empty());
            if self.status_item_at(hover.at).is_some() {
                self.redraw = true;
            }
            if let Some(pane) = hover.rested.and_then(|id| self.panes.get_mut(&id)) {
                self.redraw |= pane.pointer_left();
            }
        }
    }

    /// Shows the tooltip once the pointer has rested long enough. True when it appeared.
    pub(crate) fn hover_tick(&mut self, now: Instant) -> bool {
        if !self.tooltips || !matches!(self.mode, Mode::Normal) {
            return false;
        }
        let Some(hover) = &self.hover else {
            return false;
        };
        let (at, rested) = (hover.at, now.saturating_duration_since(hover.since));
        if self
            .notices
            .visible_area()
            .is_some_and(|rect| rect.contains(at.into()))
        {
            return false;
        }
        if hover.shown.is_none() && rested >= REST {
            let text = self.tooltip_at(at).unwrap_or_default();
            if let Some(hover) = &mut self.hover {
                // Nothing to say: remember it, so as not to ask again until the pointer moves.
                hover.shown = Some(text.clone());
            }
            return !text.is_empty();
        }
        let quiet = self
            .hover
            .as_ref()
            .is_some_and(|h| !h.asked && h.shown.as_ref().is_some_and(Vec::is_empty));
        if quiet && rested >= PANE_REST {
            if let Some(hover) = &mut self.hover {
                hover.asked = true;
            }
            if let Some(Hit::Pane(id)) = self.hitmap.hit(at.0, at.1).cloned() {
                if let Some(hover) = &mut self.hover {
                    hover.rested = Some(id);
                }
                let inner = self
                    .pane_inner(id)
                    .filter(|inner| contains(*inner, at.0, at.1));
                if let (Some(inner), Some(pane)) = (inner, self.panes.get_mut(&id)) {
                    let mut ctx = Ctx::new();
                    pane.pointer_rest(at.0 - inner.x, at.1 - inner.y, &mut ctx);
                    self.process_pane_requests(id, ctx.take_requests());
                }
            }
        }
        false
    }

    fn with_shortcut(&self, text: String, command: &str) -> String {
        let key = self.chord_of(command);
        if key.is_empty() {
            text
        } else {
            format!("{text}  ({key})")
        }
    }

    /// Rich multi-line tooltip for each status-bar item.
    fn status_tooltip(&self, item: StatusItem) -> Vec<String> {
        match item {
            StatusItem::Place => {
                let mut lines = Vec::new();
                if let Some(ws) = &self.remote.workspace {
                    lines.push(t!(
                        "Remote workspace: {dest} ({root})",
                        dest = ws.destination,
                        root = ws.root
                    ));
                } else {
                    lines.push(t!("Workspace: {place}", place = self.ws.target.label()));
                }
                if let Some(details) = self.remote.connection_details(Instant::now()) {
                    lines.extend(details);
                }
                lines.push(tr("Click opens workspace menu").to_string());
                lines
            }
            StatusItem::Git => {
                let mut lines = Vec::new();
                if let Some(badge) = &self.git_badge.badge {
                    let mut header = t!("Git branch: {branch}", branch = badge.branch);
                    let mut sync = Vec::new();
                    if badge.ahead > 0 {
                        sync.push(t!("{n} ahead", n = badge.ahead));
                    }
                    if badge.behind > 0 {
                        sync.push(t!("{n} behind", n = badge.behind));
                    }
                    if !sync.is_empty() {
                        header.push_str(&format!(" ({})", sync.join(", ")));
                    }
                    lines.push(header);
                } else {
                    lines.push(tr("Git").to_string());
                }
                lines.push(tr("Click toggles Git panel").to_string());
                lines
            }
            StatusItem::Problems => {
                let (errors, warnings) = self.problem_counts();
                vec![
                    t!(
                        "Problems: {errors} errors, {warnings} warnings",
                        errors,
                        warnings
                    ),
                    tr("Click toggles Problems panel").to_string(),
                ]
            }
            StatusItem::Message => {
                let mut lines = Vec::new();
                if let Some(msg) = self
                    .notices
                    .active
                    .front()
                    .map(|n| &n.text)
                    .or_else(|| self.status.as_ref().map(|(msg, _)| msg))
                {
                    let single = msg.replace('\n', " ⏎ ");
                    lines.push(cut_to(&single, 60));
                } else {
                    lines.push(tr("No messages yet.").to_string());
                }
                lines.push(tr("Click opens notifications").to_string());
                lines
            }
            StatusItem::Cursor => {
                let mut lines = Vec::new();
                if let Some(pane) = self.panes.get(&self.focused_id()) {
                    let title = pane.status_title();
                    let status = pane.status().map(|s| tr(&s).to_string());
                    match status {
                        Some(st) if !title.is_empty() => lines.push(format!("{title} · {st}")),
                        Some(st) => lines.push(st),
                        None if !title.is_empty() => lines.push(title),
                        None => {}
                    }
                }
                lines.push(tr("Click goes to a line").to_string());
                lines
            }
            StatusItem::Language => {
                let mut lines = Vec::new();
                if let Some((lang, state)) = self.language_and_state() {
                    let name = display_language(&lang);
                    let state_label = match state {
                        Some(ServerState::Running) => tr("running").to_string(),
                        Some(ServerState::Starting) => tr("starting").to_string(),
                        Some(ServerState::Failed(reason)) => t!("failed: {reason}", reason),
                        Some(ServerState::Stopped) | None => tr("stopped").to_string(),
                    };
                    lines.push(format!("{name} · {state_label}"));
                    if lang == "jx" {
                        if !self.lsp.enabled(&lang) {
                            lines.push(t!("JX is disabled in [lsp.jx]."));
                        } else {
                            lines
                                .push(self.with_shortcut(tr("Complete").into(), "editor.complete"));
                            if self.lsp.local_buffer_only(&lang) {
                                lines.push(t!("JX completion is local. Update Robotou on the SSH host for cross-module support."));
                            }
                        }
                    }
                } else {
                    lines.push(tr("Language server").to_string());
                }
                lines.push(tr("Click opens language server menu").to_string());
                lines
            }
            StatusItem::Sync => {
                let (label, command) = if self.sync_view.running {
                    ("Sync history", "sync.history")
                } else {
                    ("Sync selected modules now", "sync.now")
                };
                vec![self.with_shortcut(tr(label).into(), command)]
            }
            StatusItem::SyncSetup => {
                vec![self.with_shortcut(
                    tr("Select modules in Settings → Automatic sync").into(),
                    "sync.settings",
                )]
            }
            StatusItem::SyncRetry => {
                let mut lines =
                    vec![self.with_shortcut(tr("Retry failed sync modules").into(), "sync.retry")];
                lines.extend(self.sync_view.failed_modules().map(str::to_owned));
                lines
            }
            StatusItem::Jobs => {
                let views = self.job_views();
                let mut lines = vec![t!("Running jobs: {count}", count = views.len())];
                if let Some(newest) = views.last() {
                    lines.push(cut_to(&newest.title, 56));
                }
                lines.push(tr("Click opens jobs menu").to_string());
                lines
            }
            StatusItem::Keys => vec![tr("Show all keys").into()],
            StatusItem::Metrics => self.metrics_tooltip_lines(),
        }
    }

    /// The lines of the tooltip for what is at `at`, if it has one.
    pub(crate) fn tooltip_at(&self, at: (u16, u16)) -> Option<Vec<String>> {
        let (x, y) = at;
        if let Some((_, item)) = self.status_targets.iter().find(|(r, _)| contains(*r, x, y)) {
            return Some(self.status_tooltip(*item));
        }
        if let Some((_, action)) = self.hint_targets.iter().find(|(r, _)| contains(*r, x, y)) {
            let HintAction::Command(command) = action else {
                return None;
            };
            let id = command.split_whitespace().next().unwrap_or_default();
            let title = self.registry.get(id)?.title.clone();
            return Some(vec![tr(&title).to_string()]);
        }
        let line = match self.hitmap.hit(x, y)? {
            Hit::Tool(id, index) => {
                let tool = self.panes.get(id)?.toolbar().into_iter().nth(*index)?;
                let mut command = tool.command.clone();
                for arg in &tool.args {
                    command.push(' ');
                    command.push_str(arg);
                }
                let mut lines = vec![self.with_shortcut(tr(&tool.tip).to_string(), &command)];
                if !tool.enabled {
                    lines.push(tr("Not available now").to_string());
                }
                return Some(lines);
            }
            Hit::Tab(index) => {
                let tab = self.ws.tabs.get(*index)?;
                return Some(vec![
                    tab.name.clone(),
                    tr("Click shows it; drag it to move it").to_string(),
                ]);
            }
            Hit::StackTab(id) => {
                return Some(vec![
                    self.panes.get(id)?.title(),
                    tr("Click shows it, middle click closes it; drag it to move it").to_string(),
                ]);
            }
            Hit::StackClose(_) => self.with_shortcut(tr("Close pane").to_string(), "pane.close"),
            Hit::DockToggle(name) => {
                let command = format!("panel.toggle_{name}");
                let command = match *name {
                    "term" => "panel.toggle_terminal".to_string(),
                    _ => command,
                };
                let title = self.registry.get(&command)?.title.clone();
                self.with_shortcut(tr(&title).to_string(), &command)
            }
            Hit::Divider(_) => tr("Drag to resize; double click resets").to_string(),
            Hit::Pane(id) => {
                let inner = self.pane_inner(*id)?;
                if !contains(inner, x, y) {
                    return None;
                }
                return self.panes.get(id)?.tooltip(x - inner.x, y - inner.y);
            }
            #[cfg(feature = "desktop")]
            Hit::Launcher("background") => {
                return Some(vec![tr("Workspace background").to_owned()])
            }
            Hit::Launcher(name) => {
                let launcher = crate::app::Launcher::from_label(name)?;
                let open = self.launcher_open(launcher);
                let action = if open {
                    tr("Click closes it")
                } else {
                    tr("Click opens it over the screen")
                };
                return Some(vec![tr(launcher.word()).to_string(), action.to_string()]);
            }
            Hit::AddonLauncher { addon, launcher } => {
                let addon = robotou_addon_api::AddonId::new(addon.clone()).ok()?;
                let registry = crate::addons::registry().lock().ok()?;
                let descriptor = registry.descriptor(&addon)?;
                let contribution = descriptor
                    .launchers
                    .iter()
                    .find(|item| item.id.as_str() == launcher)?;
                return Some(vec![tr(contribution.title).to_string()]);
            }
            Hit::AddonAction(cmd) => {
                let menu = self.addon_menu()?;
                let item = menu.items.iter().find(|m| m.command.as_str() == cmd)?;
                self.with_shortcut(tr(&item.label).to_owned(), cmd)
            }
            Hit::AddonScroll(_) => tr("Actions").to_string(),
            Hit::Backdrop => tr("Click closes the box").to_string(),
            Hit::MainMenu | Hit::Menu(_) => return None,
        };
        Some(vec![line])
    }
}

/// Both the text grid and the desktop image layer need the same tooltip bounds.
pub(crate) fn layout(screen: Rect, app: &App) -> Option<(Rect, &[String])> {
    let hover = app.hover.as_ref()?;
    let lines = hover.shown.as_deref()?;
    if lines.is_empty() || !matches!(app.mode, Mode::Normal) {
        return None;
    }
    let (x, y) = hover.at;
    let width = lines.iter().map(|l| l.width()).max().unwrap_or(0) as u16 + 4;
    let width = width.min(screen.width);
    let height = (lines.len() as u16 + 2).min(screen.height);
    let below = y + 1 + height <= screen.bottom();
    let top = if below {
        y + 1
    } else {
        y.saturating_sub(height)
    };
    let left = x.min(screen.right().saturating_sub(width));
    Some((Rect::new(left, top, width, height), lines))
}

pub fn render(frame: &mut Frame, screen: Rect, app: &App) {
    let Some((area, lines)) = layout(screen, app) else {
        return;
    };

    let bg = Style::default().fg(Color::White).bg(Color::Black);
    let header_style = Style::default()
        .fg(Color::Cyan)
        .bg(Color::Black)
        .add_modifier(Modifier::BOLD);
    let hint_style = Style::default().fg(Color::Gray).bg(Color::Black);
    let border_style = Style::default().fg(Color::Cyan).bg(Color::Black);

    let last = lines.len().saturating_sub(1);
    let text: Vec<Line> = lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let style = if lines.len() > 1 && i == 0 {
                header_style
            } else if lines.len() > 1 && i == last {
                hint_style
            } else {
                bg
            };
            Line::styled(format!(" {l} "), style)
        })
        .collect();
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(text)
            .style(bg)
            .block(Block::bordered().style(bg).border_style(border_style)),
        area,
    );
}

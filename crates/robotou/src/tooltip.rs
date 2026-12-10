//! Tooltips: when the pointer rests on a toolbar button, a tab, a panel word, a divider, a hint
//! or a status item, a small box near it says what it is and what a click does, with the key
//! of its command. It goes when the pointer moves or a key or button is pressed.
//! `[ui] tooltips = false` turns them off.

use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use robotou_core::hitmap::{contains, Hit};
use robotou_core::i18n::tr;
use robotou_core::{t, Ctx, PaneId};
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::hintbar::HintAction;
use crate::modes::Mode;
use crate::statusbar::StatusItem;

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
    /// The pointer moved to `at`: a tooltip shown goes, and a new one may come after [`REST`].
    pub(crate) fn pointer_moved(&mut self, at: (u16, u16), now: Instant) {
        if self.hover.as_ref().is_some_and(|h| h.at == at) {
            return;
        }
        self.hide_tooltip();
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
                    self.process_requests(ctx.take_requests());
                }
            }
        }
        false
    }

    /// The lines of the tooltip for what is at `at`, if it has one.
    pub(crate) fn tooltip_at(&self, at: (u16, u16)) -> Option<Vec<String>> {
        let (x, y) = at;
        let with_key = |text: String, command: &str| {
            let key = self.chord_of(command);
            if key.is_empty() {
                text
            } else {
                format!("{text}  ({key})")
            }
        };
        if let Some((_, item)) = self.status_targets.iter().find(|(r, _)| contains(*r, x, y)) {
            let line = match item {
                StatusItem::Place => t!(
                    "{place}: click to open another workspace",
                    place = self.ws.target.label()
                ),
                StatusItem::Git => tr("Git branch: click shows the git panel").to_string(),
                StatusItem::Problems => tr("Problems: click lists them").to_string(),
                StatusItem::Message => tr("Click shows the last messages").to_string(),
                StatusItem::Cursor => tr("Click goes to a line").to_string(),
                StatusItem::Language => tr("Language server: click shows its state").to_string(),
                StatusItem::Jobs => tr("Jobs running: click lists them, and stops one").to_string(),
            };
            return Some(vec![line]);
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
                let mut lines = vec![with_key(tr(&tool.tip).to_string(), &command)];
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
            Hit::StackClose(_) => with_key(tr("Close pane").to_string(), "pane.close"),
            Hit::DockToggle(name) => {
                let command = format!("panel.toggle_{name}");
                let command = match *name {
                    "term" => "panel.toggle_terminal".to_string(),
                    _ => command,
                };
                let title = self.registry.get(&command)?.title.clone();
                with_key(tr(&title).to_string(), &command)
            }
            Hit::Divider(_) => tr("Drag to resize; double click resets").to_string(),
            Hit::Pane(id) => {
                let inner = self.pane_inner(*id)?;
                if !contains(inner, x, y) {
                    return None;
                }
                return self.panes.get(id)?.tooltip(x - inner.x, y - inner.y);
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
            Hit::Backdrop => tr("Click closes the box").to_string(),
            Hit::MainMenu | Hit::Menu(_) => return None,
        };
        Some(vec![line])
    }
}

/// Draws the tooltip under the pointer (above it near the bottom), inside `screen`.
pub fn render(frame: &mut Frame, screen: Rect, app: &App) {
    let Some(lines) = app.hover.as_ref().and_then(|h| h.shown.as_ref()) else {
        return;
    };
    if lines.is_empty() || !matches!(app.mode, Mode::Normal) {
        return;
    }
    let (x, y) = app.hover.as_ref().map(|h| h.at).unwrap_or_default();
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
    let area = Rect::new(left, top, width, height);
    let text: Vec<Line> = lines.iter().map(|l| Line::raw(format!(" {l}"))).collect();
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(text)
            .block(Block::bordered().border_style(Style::default().fg(Color::DarkGray))),
        area,
    );
}

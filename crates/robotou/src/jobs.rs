//! Long jobs in the app: the status line shows the newest one with a spinner, how far along it
//! is and how long it has taken; `jobs` lists them all, and one that can stop is stopped there.

use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use robotou_core::i18n::tr;
use robotou_core::jobs::{spinner, JobView, JobWatch};
use robotou_core::t;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::modes::Mode;
use crate::ui;

/// Width of the bar drawn for a job whose total is known.
const BAR: usize = 12;

/// The open jobs list.
#[derive(Debug, Default)]
pub struct JobsState {
    pub selected: usize,
    /// When opened from the status bar, anchored upward above the clicked item.
    pub anchor: Option<(u16, u16)>,
}

/// Computes the popup box for the jobs list: anchored upward above the status bar when clicked
/// there, else centred on screen.
pub fn area(screen: Rect, app: &App, state: &JobsState) -> Rect {
    let Some((ax, _)) = state.anchor else {
        return ui::popup_area(screen);
    };
    let views = app.job_views();
    let rows = (views.len() * 2).max(1);
    let height = ((rows + 2) as u16).min(18).min(screen.height);
    let width = screen.width.min(64);
    let status_top = ui::regions(screen, app.hint_row()).status.y;
    let y = status_top.saturating_sub(height);
    let right_x = screen.right().saturating_sub(width);
    let x = ax.saturating_sub(width / 2).min(right_x).max(screen.x);
    Rect::new(x, y, width, height)
}

/// `▕██████░░░░░░▏` for a fraction done.
pub fn bar(fraction: f64) -> String {
    let full = ((fraction.clamp(0.0, 1.0) * BAR as f64).round() as usize).min(BAR);
    format!("▕{}{}▏", "█".repeat(full), "░".repeat(BAR - full))
}

/// The status line's text for the running jobs: the newest, and how many others.
pub fn status_text(views: &[JobView]) -> Option<String> {
    let newest = views.last()?;
    let mut text = format!(" {} {}", spinner(newest.elapsed), newest.short());
    if views.len() > 1 {
        text.push_str(&format!(" {}", t!("+{more} more", more = views.len() - 1)));
    }
    text.push(' ');
    Some(text)
}

impl App {
    /// Shows `job` until it ends.
    pub(crate) fn add_job(&mut self, job: JobWatch) {
        if !job.ended() && !self.jobs.contains(&job) {
            self.jobs.push(job);
            self.changed = true;
        }
    }

    /// The jobs running now, oldest first.
    pub(crate) fn job_views(&self) -> Vec<JobView> {
        self.jobs
            .iter()
            .filter(|j| !j.ended())
            .map(JobWatch::view)
            .collect()
    }

    /// Forgets the jobs that ended; true when the screen should be drawn again (a job ended, or
    /// the spinner turned).
    pub(crate) fn poll_jobs(&mut self) -> bool {
        let before = self.jobs.len();
        self.jobs.retain(|j| !j.ended());
        let mut dirty = self.jobs.len() != before;
        if let Mode::Jobs(state) = &mut self.mode {
            state.selected = state.selected.min(self.jobs.len().saturating_sub(1));
        }
        if let Some(newest) = self.jobs.last() {
            let frame = newest.view().elapsed.as_millis() / 100;
            dirty |= frame != self.jobs_frame;
            self.jobs_frame = frame;
        }
        dirty
    }

    /// `jobs`: the list of running jobs.
    pub(crate) fn open_jobs(&mut self) {
        self.open_jobs_at(None);
    }

    /// Opens the jobs list, optionally anchored upward above a status-bar click.
    pub(crate) fn open_jobs_at(&mut self, anchor: Option<(u16, u16)>) {
        self.mode = Mode::Jobs(JobsState {
            selected: self.jobs.len().saturating_sub(1),
            anchor,
        });
    }

    /// Asks the chosen job to stop.
    fn stop_selected_job(&mut self) {
        let Mode::Jobs(state) = &self.mode else {
            return;
        };
        let Some(job) = self.jobs.get(state.selected).cloned() else {
            return;
        };
        let title = job.view().title;
        if job.cancel() {
            self.notify(t!("stopping {title}…", title));
        } else {
            self.notify(t!("{title} cannot be stopped; it ends by itself", title));
        }
    }

    pub(crate) fn handle_jobs_key(&mut self, key: KeyEvent) {
        let count = self.jobs.len();
        let Mode::Jobs(state) = &mut self.mode else {
            return;
        };
        match key.code {
            KeyCode::Esc | KeyCode::Enter => self.mode = Mode::Normal,
            KeyCode::Up => state.selected = state.selected.saturating_sub(1),
            KeyCode::Down => state.selected = (state.selected + 1).min(count.saturating_sub(1)),
            KeyCode::Delete | KeyCode::Char('x') | KeyCode::Char('s') => self.stop_selected_job(),
            _ => {}
        }
    }

    /// A click on a job chooses it; a click outside closes the list.
    pub(crate) fn handle_jobs_mouse(&mut self, ev: MouseEvent) {
        if ev.kind != MouseEventKind::Down(MouseButton::Left) {
            return;
        }
        let Mode::Jobs(state) = &self.mode else {
            return;
        };
        let area = area(self.screen, self, state);
        let inside = ev.column >= area.x
            && ev.column < area.x + area.width
            && ev.row >= area.y
            && ev.row < area.y + area.height;
        if !inside {
            self.mode = Mode::Normal;
            return;
        }
        let count = self.jobs.len();
        if let Mode::Jobs(state) = &mut self.mode {
            // Two rows a job.
            let row = usize::from(ev.row.saturating_sub(area.y + 1)) / 2;
            if row < count {
                state.selected = row;
            }
        }
    }
}

pub fn render(frame: &mut Frame, screen: Rect, app: &App, state: &JobsState) {
    let area = area(screen, app, state);
    frame.render_widget(Clear, area);
    let block = Block::bordered().title(format!(" {} ", tr("Jobs")));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let views = app.job_views();
    let width = usize::from(inner.width);
    let mut lines = Vec::new();
    if views.is_empty() {
        lines.push(Line::styled(
            tr("no jobs are running").to_string(),
            Style::default().fg(Color::Gray),
        ));
    }
    // Two rows a job: the title, then what it does, how far and for how long, with a bar.
    for (i, view) in views.iter().enumerate() {
        let style = if i == state.selected {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        let title = format!("{} {}", spinner(view.elapsed), view.title);
        let title = robotou_core::cells::cut(&title, width);
        let pad = " ".repeat(width.saturating_sub(title.width()));
        lines.push(Line::styled(
            format!("{title}{pad}"),
            style.add_modifier(Modifier::BOLD),
        ));
        let bar = view
            .fraction()
            .map(|f| format!("{} {}%", bar(f), view.percent().unwrap_or(0)))
            .unwrap_or_default();
        let mut parts = Vec::new();
        if let Some(phase) = &view.phase {
            parts.push(phase.clone());
        }
        let amount = view.amount_only();
        if !amount.is_empty() {
            parts.push(amount);
        }
        parts.push(robotou_core::jobs::clock(view.elapsed));
        if view.cancelling {
            parts.push(tr("stopping").to_string());
        }
        let detail = format!("  {}", parts.join(" · "));
        let detail = robotou_core::cells::cut(&detail, width.saturating_sub(bar.width() + 1));
        let gap = width.saturating_sub(detail.width() + bar.width());
        let mut spans = vec![Span::styled(format!("{detail}{}", " ".repeat(gap)), style)];
        if !bar.is_empty() {
            spans.push(Span::styled(bar, style.fg(Color::Cyan)));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_fills_with_the_fraction() {
        assert_eq!(bar(0.0), "▕░░░░░░░░░░░░▏");
        assert_eq!(bar(0.5), "▕██████░░░░░░▏");
        assert_eq!(bar(1.0), "▕████████████▏");
    }
}

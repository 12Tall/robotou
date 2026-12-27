//! The Session manager (`sessions`, Sessions → Session manager): what robotou keeps for the workspace.
//! Its kept terminal sessions, here and on its host, with whether a terminal shows them,
//! how long they have been idle, the program in front and the folder; its kept jobs on the host
//! (M8-5c), with how they stand, how long they ran and how much they wrote; and what runs for it
//! while connected (language servers, the debugger, port forwards). Enter shows a session in the
//! terminal panel or a job's output in an editor tab; `x` ends one after asking; on a job `i`
//! interrupts it, `a` runs it again, `c` copies its command, `f` forgets it (`F`: every finished
//! one); `o` lists other workspaces' jobs too; F5 lists again. The app keeps the list up to date.

use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::cells;
use robotou_core::clipboard::Clipboard;
use robotou_core::i18n::tr;
use robotou_core::marking::Marking;
use robotou_core::sessions::{
    short_duration, short_size, AttachedRow, JobRow, SessionPlace, SessionRow, SessionsView,
};
use robotou_core::t;
use robotou_core::{is_text_field_key, Ctx, Handled, Pane, PaneEvent, PaneKind};

mod browser;

use super::list::{
    enter, menu_item, render_tree_rows, row_tip, set_first, ListCursor, ListMouse, OPEN,
};

/// A row that can be selected.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    Session(SessionRow),
    Job(JobRow),
    Attached(AttachedRow),
}

fn device(row: &AttachedRow) -> bool {
    row.restart
        .as_deref()
        .is_some_and(|id| id.starts_with("device\t"))
}

impl Item {
    /// What stays the same while the row changes, to keep the highlight on it.
    fn key(&self) -> String {
        match self {
            Item::Session(row) => format!("s {} {}", row.place.word(), row.session.name),
            Item::Job(job) => format!("j {}", job.id),
            Item::Attached(row) => format!("a {} {}", row.kind, row.what),
        }
    }

    fn mark_key(&self) -> Option<String> {
        match self {
            Item::Session(_) | Item::Job(_) => Some(self.key()),
            Item::Attached(_) => None,
        }
    }
}

/// What `x` asked to end, waiting for `y`.
#[derive(Debug, Clone)]
enum Confirm {
    Device(String),
    Session(SessionRow),
    Job(JobRow),
    Many {
        generation: u64,
        keys: Vec<String>,
        items: Vec<Item>,
    },
}

/// The order of the jobs (`s` goes to the next).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum JobSort {
    #[default]
    Newest,
    Name,
    Running,
    Cpu,
    Memory,
    Output,
    Duration,
}

impl JobSort {
    fn next(self) -> JobSort {
        match self {
            JobSort::Newest => JobSort::Name,
            JobSort::Name => JobSort::Running,
            JobSort::Running => JobSort::Cpu,
            JobSort::Cpu => JobSort::Memory,
            JobSort::Memory => JobSort::Output,
            JobSort::Output => JobSort::Duration,
            JobSort::Duration => JobSort::Newest,
        }
    }

    fn word(self) -> String {
        match self {
            JobSort::Newest => t!("newest first"),
            JobSort::Name => t!("by name"),
            JobSort::Running => t!("running first"),
            JobSort::Cpu => t!("by CPU"),
            JobSort::Memory => t!("by memory"),
            JobSort::Output => t!("by output"),
            JobSort::Duration => t!("longest first"),
        }
    }

    /// Puts `jobs` (listed newest first) in this order; ties keep the newest first.
    fn apply(self, jobs: &mut [&JobRow]) {
        match self {
            JobSort::Newest => {}
            JobSort::Name => jobs.sort_by_key(|j| j.name.to_lowercase()),
            JobSort::Running => jobs.sort_by_key(|j| !j.running),
            JobSort::Cpu => jobs.sort_by_key(|j| std::cmp::Reverse(j.cpu)),
            JobSort::Memory => jobs.sort_by_key(|j| std::cmp::Reverse(j.memory)),
            JobSort::Output => jobs.sort_by_key(|j| std::cmp::Reverse(j.output)),
            JobSort::Duration => jobs.sort_by_key(|j| std::cmp::Reverse(j.duration)),
        }
    }
}

/// The session manager and legacy saved Sessions panes.
pub struct SessionsPane {
    browser: browser::Browser,
    view: Arc<SessionsView>,
    cursor: ListCursor,
    confirm: Option<Confirm>,
    clipboard: Clipboard,
    /// Only rows holding this text (any case) are shown.
    filter: String,
    /// Keys go to the filter (after `/`, until Enter or Esc).
    filtering: bool,
    sort: JobSort,
    marks: Marking<String>,
    content: robotou_core::scrollbar::ScrollContent,
    empty_action_hits: Vec<(u16, std::ops::Range<u16>, &'static str)>,
}

impl Default for SessionsPane {
    fn default() -> Self {
        Self::with_clipboard(Clipboard::new())
    }
}

impl SessionsPane {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_clipboard(clipboard: Clipboard) -> Self {
        SessionsPane {
            browser: Default::default(),
            view: Arc::default(),
            cursor: ListCursor::default(),
            confirm: None,
            clipboard,
            filter: String::new(),
            filtering: false,
            sort: JobSort::default(),
            marks: Marking::default(),
            content: robotou_core::scrollbar::ScrollContent::new(),
            empty_action_hits: Vec::new(),
        }
    }

    /// Whether a row with these texts passes the filter.
    fn passes(&self, texts: &[&str]) -> bool {
        if self.filter.is_empty() {
            return true;
        }
        let wanted = self.filter.to_lowercase();
        texts.iter().any(|t| t.to_lowercase().contains(&wanted))
    }

    /// The sessions at `place` that pass the filter.
    fn sessions_at(&self, place: SessionPlace) -> Vec<&SessionRow> {
        self.view
            .rows
            .iter()
            .filter(|r| r.place == place)
            .filter(|r| {
                self.passes(&[
                    &r.session.name,
                    &r.session.display_name,
                    &r.session.command,
                    &r.session.dir,
                ])
            })
            .collect()
    }

    /// The jobs that pass the filter, in the chosen order.
    fn jobs(&self) -> Vec<&JobRow> {
        let mut jobs: Vec<&JobRow> = self
            .view
            .jobs
            .iter()
            .flatten()
            .filter(|j| self.passes(&[&j.name, &j.command, &j.dir, &j.state]))
            .collect();
        self.sort.apply(&mut jobs);
        jobs
    }

    /// The attached programs that pass the filter.
    fn attached(&self) -> Vec<&AttachedRow> {
        self.view
            .attached
            .iter()
            .filter(|r| self.passes(&[&r.kind, &r.what, &r.state]))
            .collect()
    }

    /// A key while the filter is being typed.
    fn type_filter(&mut self, key: &KeyEvent) -> Handled {
        match key.code {
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.filter.push(c);
            }
            KeyCode::Backspace => {
                self.filter.pop();
            }
            KeyCode::Enter => self.filtering = false,
            KeyCode::Esc => {
                self.filter.clear();
                self.filtering = false;
            }
            _ if is_text_field_key(key) => {}
            _ => return Handled::No,
        }
        self.cursor.selected = 0;
        Handled::Yes
    }

    /// The rows in the order drawn: sessions here, on the host, the host's jobs, then what is
    /// attached.
    fn items(&self) -> Vec<Item> {
        let sessions = |place| {
            self.sessions_at(place)
                .into_iter()
                .cloned()
                .map(Item::Session)
        };
        sessions(SessionPlace::Local)
            .chain(sessions(SessionPlace::Host))
            .chain(self.jobs().into_iter().cloned().map(Item::Job))
            .chain(self.attached().into_iter().cloned().map(Item::Attached))
            .collect()
    }

    fn selected(&self) -> Option<Item> {
        self.items().get(self.cursor.selected).cloned()
    }

    pub(crate) fn selected_terminal(&self) -> Option<SessionRow> {
        match self.selected()? {
            Item::Session(row) => Some(row),
            _ => None,
        }
    }

    fn markable_keys(&self) -> Vec<String> {
        self.items()
            .into_iter()
            .filter_map(|item| item.mark_key())
            .collect()
    }

    fn all_markable_items(&self) -> Vec<Item> {
        self.view
            .rows
            .iter()
            .cloned()
            .map(Item::Session)
            .chain(self.view.jobs.iter().flatten().cloned().map(Item::Job))
            .collect()
    }

    fn marked_items(&self) -> Vec<Item> {
        self.all_markable_items()
            .into_iter()
            .filter(|item| item.mark_key().is_some_and(|key| self.marks.contains(&key)))
            .collect()
    }

    fn marked_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .marked_items()
            .into_iter()
            .filter_map(|item| item.mark_key())
            .collect();
        keys.sort();
        keys
    }

    // Tooltips and selection use the same layout, without clipping long details.
    fn lines(&self) -> (Vec<Line<'static>>, Vec<usize>) {
        self.tree_lines(256)
    }

    fn tree_lines(&self, width: usize) -> (Vec<Line<'static>>, Vec<usize>) {
        self.tree_lines_with_actions(width, true)
    }

    fn empty_actions(&self) -> Vec<(String, &'static str)> {
        if !self.items().is_empty() || !self.filter.is_empty() {
            return Vec::new();
        }
        let mut actions = Vec::new();
        if self.browser.main_window() {
            actions.push((
                format!("[l {}]", tr("Open local folder")),
                "workspace.open_local_prompt",
            ));
        }
        actions.push((format!("[n {}]", tr("New terminal")), "term.new"));
        actions
    }

    fn tree_lines_with_actions(
        &self,
        width: usize,
        include_empty_actions: bool,
    ) -> (Vec<Line<'static>>, Vec<usize>) {
        let dim = Style::default().fg(Color::DarkGray);
        let mut lines = Vec::new();
        let mut at = Vec::new();
        if let Some(confirm) = &self.confirm {
            confirm_lines(confirm, &mut lines);
        }
        if self.filtering || !self.filter.is_empty() {
            let yellow = Style::default().fg(Color::Yellow);
            let mut spans = vec![Span::styled(format!("/ {}", self.filter), yellow)];
            if self.filtering {
                spans.push(robotou_core::caret::bar(yellow));
            }
            lines.push(Line::from(spans));
        }
        let empty = self.items().is_empty();
        let groups = [
            (
                SessionPlace::Local,
                Some(&self.view.local_heading),
                &self.view.local_note,
            ),
            (
                SessionPlace::Host,
                self.view.host_heading.as_ref(),
                &self.view.host_note,
            ),
        ];
        for (place, heading, note) in groups {
            let Some(heading) = heading else {
                continue;
            };
            if !lines.is_empty() {
                lines.push(group_divider_line(width));
            }
            let rows = self.sessions_at(place);
            lines.push(group_header_line(heading, Some(rows.len()), width));
            if let Some(note) = note {
                lines.push(Line::styled(format!("  {note}"), dim));
            } else if rows.is_empty() {
                lines.push(Line::styled(format!("  {}", tr("no sessions")), dim));
            }
            let last = rows.len().saturating_sub(1);
            for (idx, row) in rows.into_iter().enumerate() {
                at.push(lines.len());
                let key = Item::Session(row.clone()).key();
                lines.push(tree_session_line(
                    row,
                    idx == last,
                    self.marks.contains(&key),
                    width,
                ));
            }
        }
        if self.view.jobs.is_some() {
            let jobs = self.jobs();
            lines.push(if lines.is_empty() {
                Line::raw("")
            } else {
                group_divider_line(width)
            });
            let mut heading = match (self.view.host_heading.is_some(), self.view.others) {
                (true, true) => t!("Jobs on the host · all workspaces"),
                (true, false) => t!("Jobs on the host"),
                (false, true) => t!("Jobs · all workspaces"),
                (false, false) => t!("Jobs"),
            };
            if self.sort != JobSort::Newest {
                heading = format!("{heading} · {}", self.sort.word());
            }
            lines.push(group_header_line(&heading, Some(jobs.len()), width));
            if let Some(note) = &self.view.jobs_note {
                lines.push(Line::styled(format!("  {note}"), dim));
            } else if jobs.is_empty() {
                lines.push(Line::styled(format!("  {}", tr("no jobs")), dim));
            }
            let last = jobs.len().saturating_sub(1);
            for (idx, job) in jobs.into_iter().enumerate() {
                at.push(lines.len());
                let key = Item::Job(job.clone()).key();
                lines.push(tree_job_line(
                    job,
                    idx == last,
                    self.marks.contains(&key),
                    width,
                ));
            }
        }
        let attached = self.attached();
        if !attached.is_empty() {
            lines.push(if lines.is_empty() {
                Line::raw("")
            } else {
                group_divider_line(width)
            });
            lines.push(group_header_line(
                tr("Attached while connected"),
                Some(attached.len()),
                width,
            ));
            let last = attached.len().saturating_sub(1);
            for (idx, row) in attached.into_iter().enumerate() {
                at.push(lines.len());
                lines.push(tree_attached_line(row, idx == last, width));
            }
        }
        if empty {
            if !self.filter.is_empty() {
                lines.push(Line::raw(t!("No matches. Esc clears the filter.")));
            } else if include_empty_actions {
                let action = Style::default().fg(Color::Cyan);
                lines.extend(
                    self.empty_actions()
                        .into_iter()
                        .map(|(label, _)| Line::styled(label, action)),
                );
            }
        }
        (lines, at)
    }

    /// `y` or another key after `x`.
    fn answer(&mut self, confirm: Confirm, key: &KeyEvent, ctx: &mut Ctx) {
        let yes = key.code == KeyCode::Char('y') && key.modifiers == KeyModifiers::NONE;
        match (confirm, yes) {
            (Confirm::Device(name), true) => ctx.run("sessions.device_close", vec![name]),
            (Confirm::Device(_), false) => (),
            (Confirm::Session(row), true) => ctx.run(
                "sessions.end",
                vec![row.place.word().into(), row.session.name.clone()],
            ),
            (Confirm::Session(row), false) => {
                ctx.notify(t!("{name} keeps running", name = row.session.name))
            }
            (Confirm::Job(job), true) => ctx.run("sessions.job_end", vec![job.id]),
            (Confirm::Job(job), false) => ctx.notify(t!("{name} keeps running", name = job.name)),
            (
                Confirm::Many {
                    generation,
                    keys,
                    items,
                },
                true,
            ) => {
                let now = self.marked_keys();
                if generation != self.marks.generation() || keys != now {
                    ctx.notify(t!("marks changed; nothing was ended"));
                    return;
                }
                let args = items
                    .into_iter()
                    .filter_map(|item| match item {
                        Item::Session(row) => {
                            Some(format!("s\t{}\t{}", row.place.word(), row.session.name))
                        }
                        Item::Job(job) => Some(format!("j\t{}", job.id)),
                        Item::Attached(_) => None,
                    })
                    .collect();
                ctx.run("sessions.end_many", args);
            }
            (Confirm::Many { .. }, false) => ctx.notify(t!("the sessions and jobs keep running")),
        }
    }

    /// A job action on the selected row, when it is a job.
    fn on_job(&mut self, key: char, ctx: &mut Ctx) -> Handled {
        let Some(Item::Job(job)) = self.selected() else {
            if key == 'c' {
                if let Some(Item::Attached(row)) = self.selected() {
                    self.clipboard.set(&row.what);
                    ctx.notify(t!("copied: {what}", what = row.what));
                    return Handled::Yes;
                }
            }
            ctx.notify(tr("that is for a job: choose one under Jobs on the host"));
            return Handled::Yes;
        };
        match key {
            'i' if job.running => ctx.run("sessions.job_interrupt", vec![job.id]),
            'a' => ctx.run("sessions.job_again", vec![job.id]),
            'c' => {
                self.clipboard.set(&job.command);
                ctx.notify(t!("copied: {what}", what = job.command));
            }
            'f' if !job.running => ctx.run("sessions.job_forget", vec![job.id]),
            'i' | 'f' => ctx.notify(if key == 'i' {
                t!("{name} has ended", name = job.name)
            } else {
                t!("{name} is running: end it first (x)", name = job.name)
            }),
            _ => return Handled::No,
        }
        Handled::Yes
    }
}

/// The question `x` asks, short lines first so a narrow tab still shows it and its keys.
fn confirm_lines(confirm: &Confirm, lines: &mut Vec<Line<'static>>) {
    let ask = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let (question, name, detail) = match confirm {
        Confirm::Device(name) => (
            tr("End this session? y ends it, other keys keep it").to_string(),
            name.clone(),
            t!("Device terminal"),
        ),
        Confirm::Session(row) => {
            let detail = if row.session.dir.is_empty() {
                t!("running {command}", command = row.session.command)
            } else {
                t!(
                    "running {command} in {dir}",
                    command = row.session.command,
                    dir = row.session.dir
                )
            };
            (
                tr("End this session? y ends it, other keys keep it").to_string(),
                row.session.name.clone(),
                detail,
            )
        }
        Confirm::Job(job) => (
            tr("End this job? y ends it (made to after 5 s), other keys keep it").to_string(),
            job.name.clone(),
            t!(
                "running {command} in {dir}",
                command = job.command,
                dir = job.dir
            ),
        ),
        Confirm::Many { items, .. } => (
            t!(
                "End {count} marked sessions and jobs? y ends them, other keys keep them",
                count = items.len()
            ),
            String::new(),
            String::new(),
        ),
    };
    if matches!(confirm, Confirm::Many { .. }) {
        lines.push(Line::styled(question, ask));
        lines.push(Line::raw(""));
        return;
    }
    lines.push(Line::styled(question, ask));
    lines.push(Line::styled(format!("  {name}"), ask));
    lines.push(Line::styled(
        format!("  {detail}"),
        Style::default().fg(Color::Yellow),
    ));
    lines.push(Line::raw(""));
}

fn group_divider_line(width: usize) -> Line<'static> {
    if width == 0 {
        Line::raw("")
    } else {
        Line::styled("─".repeat(width), Style::default().fg(Color::Indexed(237)))
    }
}

fn group_header_line(heading: &str, count: Option<usize>, width: usize) -> Line<'static> {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(Color::DarkGray);
    let count_text = count.map(|n| n.to_string());
    let right_w = count_text
        .as_deref()
        .filter(|c| width > c.len() + 6)
        .map_or(0, |c| c.len() + 1);
    let title_budget = width.saturating_sub(2 + right_w);
    let title = cells::cut(heading, title_budget);
    let title_w = cells::width(&title);
    let mut spans = vec![
        Span::styled("▾ ", Style::default().fg(Color::Cyan)),
        Span::styled(title, bold),
    ];
    if let (Some(text), true) = (count_text, right_w > 0) {
        let gap = width.saturating_sub(2 + title_w + text.len());
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(text, dim));
    }
    Line::from(spans)
}

fn tree_prefix(is_last: bool, marked: bool, icon: Span<'static>) -> Vec<Span<'static>> {
    let branch = if is_last { "└─" } else { "├─" };
    let mut spans = vec![Span::styled(
        if marked {
            branch.to_string()
        } else {
            format!("{branch} ")
        },
        Style::default().fg(Color::DarkGray),
    )];
    if marked {
        spans.push(Span::styled(
            "✓ ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(icon);
    spans
}

/// Lays out a tree row within `width` columns, prioritizing `name` and `status` when narrow.
fn layout_tree_row(
    prefix: Vec<Span<'static>>,
    name: (String, Style),
    middle: Vec<(String, Style)>,
    status: (String, Style),
    time: Option<String>,
    width: usize,
) -> Line<'static> {
    if width == 0 {
        return Line::raw("");
    }
    let prefix_w: usize = prefix.iter().map(|s| cells::width(&s.content)).sum();
    let status_w = cells::width(&status.0);
    let time_w = time.as_deref().map_or(0, |t| cells::width(t) + 2);
    let show_time = time.is_some() && width >= prefix_w + 8 + status_w + time_w;
    let right_w = status_w + if show_time { time_w } else { 0 };
    let body_budget = width.saturating_sub(prefix_w + right_w + 1);

    let shown_name = cells::cut(&name.0, body_budget);
    let name_w = cells::width(&shown_name);
    let mut rem = body_budget.saturating_sub(name_w);

    let mut spans = prefix;
    spans.push(Span::styled(shown_name, name.1));

    for (seg, style) in middle {
        if seg.is_empty() {
            continue;
        }
        let seg_w = cells::width(&seg);
        if rem >= 2 + seg_w {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(seg, style));
            rem -= 2 + seg_w;
        } else if rem >= 6 {
            let cut = cells::cut(&seg, rem - 2);
            spans.push(Span::raw("  "));
            spans.push(Span::styled(cut, style));
            break;
        } else {
            break;
        }
    }

    let used: usize = spans.iter().map(|s| cells::width(&s.content)).sum();
    let gap = width.saturating_sub(used + right_w);
    if gap > 0 {
        spans.push(Span::raw(" ".repeat(gap)));
    }
    let shown_status = cells::cut(&status.0, width.saturating_sub(used + gap));
    spans.push(Span::styled(shown_status, status.1));
    if show_time {
        if let Some(t) = time {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(t, Style::default().fg(Color::DarkGray)));
        }
    }
    Line::from(spans)
}

fn tree_session_line(row: &SessionRow, is_last: bool, marked: bool, width: usize) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let (dot, color) = match (&row.shown_here, row.elsewhere()) {
        (Some(_), _) => ("●", Color::Green),
        (None, n) if n > 0 => ("●", Color::Yellow),
        _ => ("○", Color::DarkGray),
    };
    let shown = match (&row.shown_here, row.elsewhere()) {
        (Some(_), 0) => t!("here"),
        (Some(_), n) => t!("here + {n} more", n),
        (None, 0) => t!("detached"),
        (None, _) => t!("elsewhere"),
    };
    let icon = Span::styled(
        ">_ ",
        Style::default().fg(if row.shown_here.is_some() {
            Color::Cyan
        } else {
            Color::DarkGray
        }),
    );
    let (name, name_style) = if row.session.display_name.is_empty() {
        (
            row.session.name.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        )
    } else {
        (
            row.session.display_name.clone(),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    };
    let mut middle = Vec::new();
    if !row.session.display_name.is_empty() {
        middle.push((row.session.name.clone(), dim));
    }
    middle.push((
        row.session.command.clone(),
        Style::default().fg(Color::Cyan),
    ));
    middle.push((row.session.dir.clone(), dim));
    if row.old {
        middle.push((
            tr("old name: nothing reattaches it").to_string(),
            Style::default().fg(Color::Yellow),
        ));
    }
    layout_tree_row(
        tree_prefix(is_last, marked, icon),
        (name, name_style),
        middle,
        (format!("{dot} {shown}"), Style::default().fg(color)),
        Some(short_duration(row.idle)),
        width,
    )
}

fn tree_job_line(job: &JobRow, is_last: bool, marked: bool, width: usize) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let (glyph, color) = if job.running {
        ("▶ ", Color::Green)
    } else if job.failed {
        ("✗ ", Color::Red)
    } else {
        ("✓ ", Color::DarkGray)
    };
    let dot = if job.running {
        "●"
    } else if job.failed {
        "✗"
    } else {
        "✓"
    };
    let mut middle = vec![(job.command.clone(), Style::default().fg(Color::Cyan))];
    if job.running {
        let usage = match (job.cpu, job.memory) {
            (Some(c), Some(m)) => format!("{c}% {}", short_size(m)),
            (Some(c), None) => format!("{c}%"),
            (None, Some(m)) => short_size(m),
            (None, None) => String::new(),
        };
        if !usage.is_empty() {
            middle.push((usage, Style::default().fg(Color::Magenta)));
        }
    }
    middle.push((short_size(job.output), dim));
    if job.other {
        middle.push((
            tr("another workspace").to_string(),
            Style::default().fg(Color::Yellow),
        ));
    }
    middle.push((t!("{age} ago", age = short_duration(job.age)), dim));
    middle.push((job.dir.clone(), dim));
    layout_tree_row(
        tree_prefix(
            is_last,
            marked,
            Span::styled(glyph, Style::default().fg(color)),
        ),
        (
            job.name.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        middle,
        (format!("{dot} {}", job.state), Style::default().fg(color)),
        Some(short_duration(job.duration)),
        width,
    )
}

fn tree_attached_line(row: &AttachedRow, is_last: bool, width: usize) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let active = row.state == "running" || row.state == "connected";
    let status_color = if active {
        Color::Green
    } else {
        Color::DarkGray
    };
    let dot = if active { "●" } else { "○" };
    layout_tree_row(
        tree_prefix(
            is_last,
            false,
            Span::styled("◆ ", Style::default().fg(Color::Magenta)),
        ),
        (
            row.kind.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        vec![(row.what.clone(), dim)],
        (
            format!("{dot} {}", row.state),
            Style::default().fg(status_color),
        ),
        None,
        width,
    )
}

impl Pane for SessionsPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Sessions
    }

    fn title(&self) -> String {
        let mut title = if self.marks.is_empty() {
            t!("Sessions")
        } else {
            t!("Sessions ({count} marked)", count = self.marks.len())
        };
        if self.view.unseen > 0 {
            title.push_str(&format!(" •{}", self.view.unseen));
        }
        title
    }

    fn save_state(&self) -> serde_json::Value {
        serde_json::Value::Null
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if part != robotou_core::ScrollbarPart::Sessions {
            return;
        }
        let rows = self.lines().1;
        set_first(&mut self.cursor, first, &rows);
    }

    fn render(
        &mut self,
        area: Rect,
        screen: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        self.empty_action_hits.clear();
        let mut area = area;
        if self.render_browser(&mut area, screen) {
            return;
        }
        let (mut lines, at) = self.tree_lines(usize::from(area.width));
        if at.is_empty() {
            let actions = self.empty_actions();
            let first = lines.len().saturating_sub(actions.len());
            self.empty_action_hits = actions
                .into_iter()
                .enumerate()
                .filter_map(|(offset, (label, command))| {
                    let row = first + offset;
                    (row < usize::from(area.height)).then(|| {
                        (
                            row as u16,
                            0..cells::width(&label).min(usize::from(area.width)) as u16,
                            command,
                        )
                    })
                })
                .collect();
            Paragraph::new(lines).render(area, screen);
            return;
        }
        self.cursor.clamp(at.len());
        let total = lines.len();
        let position =
            robotou_core::ScrollPosition::new(total, area.height as usize, self.cursor.top);
        let content = robotou_core::scrollbar::content_area(area, position.total > position.shown);
        if content.width != area.width {
            lines = self.tree_lines(usize::from(content.width)).0;
        }
        render_tree_rows(content, screen, lines, &at, &mut self.cursor, |i| {
            usize::from(at.binary_search(&i).is_ok())
        });
        if let Some(region) = robotou_core::scrollbar::draw(
            area,
            robotou_core::ScrollPosition::new(total, area.height as usize, self.cursor.top),
            robotou_core::ScrollbarPart::Sessions,
            self.content.get(),
            focused,
            screen,
        ) {
            scrollbars.push(region);
        }
    }

    fn popup_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if let Some(confirm) = self.confirm.take() {
            self.answer(confirm, &key, ctx);
            return Handled::Yes;
        }
        if self.filtering {
            return self.type_filter(&key);
        }
        Handled::No
    }

    fn popup_paste(&mut self, text: &str, _ctx: &mut Ctx) -> Handled {
        if !self.filtering {
            return Handled::No;
        }
        self.filter.extend(text.chars().filter(|c| !c.is_control()));
        self.cursor.selected = 0;
        Handled::Yes
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if self.popup_key(key, ctx) == Handled::Yes {
            return Handled::Yes;
        }
        if self.browse_key(&key, ctx) {
            return Handled::Yes;
        }
        if self.preview_id().is_some() {
            return Handled::No;
        }
        if key.modifiers.is_empty() {
            let command = match key.code {
                KeyCode::Char('l') if self.browser.main_window() => {
                    Some("workspace.open_local_prompt")
                }
                KeyCode::Char('n') => Some("term.new"),
                KeyCode::Char('t') => Some("sessions.devices"),
                KeyCode::Char('h') if self.view.host_heading.is_some() => Some("sessions.host"),
                KeyCode::Char('o') => Some("sessions.others"),
                _ => None,
            };
            if let Some(command) = command {
                ctx.run(command, Vec::new());
                return Handled::Yes;
            }
        }
        let items = self.items();
        let count = items.len();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl && key.code == KeyCode::Char('a') {
            let keys = items.iter().filter_map(Item::mark_key).collect::<Vec<_>>();
            let anchor = self.selected().and_then(|item| item.mark_key());
            self.marks.set(keys, anchor);
            return Handled::Yes;
        }
        if shift && matches!(key.code, KeyCode::Up | KeyCode::Down) {
            let from = self.selected().and_then(|item| item.mark_key());
            self.cursor.handle_key(&key, count);
            let to = self.selected().and_then(|item| item.mark_key());
            if let Some(to) = to {
                let from = from.unwrap_or_else(|| to.clone());
                self.marks.anchored_range(&self.markable_keys(), &from, &to);
            }
            return Handled::Yes;
        }
        if self.cursor.handle_key(&key, count) {
            return Handled::Yes;
        }
        if robotou_core::keymap::control(&key, 'c') {
            return self.on_job('c', ctx);
        }
        let find = robotou_core::keymap::control(&key, 'f');
        if !find
            && key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Handled::No;
        }
        match key.code {
            KeyCode::Enter => match self.selected() {
                Some(Item::Session(row)) => ctx.run(
                    if row.shown_here.is_none() && row.elsewhere() > 0 {
                        "sessions.share"
                    } else {
                        "sessions.show"
                    },
                    vec![row.place.word().into(), row.session.name],
                ),
                Some(Item::Job(job)) => ctx.run("sessions.job_show", vec![job.id]),
                Some(Item::Attached(row)) if device(&row)=>ctx.run("sessions.device_show",vec![row.what]),
                Some(Item::Attached(row)) => {
                    ctx.notify(t!("{kind}: {state}", kind = row.kind, state = row.state))
                }
                None => {}
            },
            KeyCode::Char(' ') => {
                if let Some(key) = self.selected().and_then(|item| item.mark_key()) {
                    self.marks.toggle(key);
                }
                self.cursor.selected = (self.cursor.selected + 1).min(count.saturating_sub(1));
            }
            KeyCode::Char('x') if !self.marks.is_empty() => {
                let items = self.marked_items();
                let keys = self.marked_keys();
                self.confirm = Some(Confirm::Many {
                    generation: self.marks.generation(),
                    keys,
                    items,
                });
            }
            KeyCode::Char('x') => match self.selected() {
                Some(Item::Session(row)) => self.confirm = Some(Confirm::Session(row)),
                Some(Item::Job(job)) if job.running => self.confirm = Some(Confirm::Job(job)),
                Some(Item::Job(job)) => {
                    ctx.notify(t!("{name} has ended: f forgets it", name = job.name))
                }
                Some(Item::Attached(row)) if device(&row)=>self.confirm=Some(Confirm::Device(row.what)),
                Some(Item::Attached(_)) => ctx.notify(tr(
                    "it ends with the connection; R restarts a language server, and each has its own command (lsp, debug, ports)",
                )),
                None => {}
            },
            _ if find => {
                self.filtering = true;
                self.cursor.selected = 0;
            }
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.cursor.selected = 0;
            }
            KeyCode::Esc if !self.marks.is_empty() => self.marks.clear(),
            KeyCode::Char('s') => {
                self.sort = self.sort.next();
                ctx.notify(t!("jobs: {order}", order = self.sort.word()));
            }
            KeyCode::Char(c @ ('i' | 'd')) if matches!(self.selected(), Some(Item::Session(_))) => {
                if let Some(Item::Session(row)) = self.selected() {
                    let command = if c == 'i' {
                        "sessions.interrupt"
                    } else {
                        "sessions.detach"
                    };
                    ctx.run(command, vec![row.place.word().into(), row.session.name]);
                }
            }
            KeyCode::Char('R') => match self.selected() {
                Some(Item::Attached(AttachedRow {
                    restart: Some(id), ..
                })) => ctx.run("sessions.restart", vec![id]),
                _ => ctx.notify(tr(
                    "R restarts a language server: choose one under Attached",
                )),
            },
            KeyCode::F(2) if key.kind == ratatui::crossterm::event::KeyEventKind::Press => match self.selected() {
                Some(Item::Session(_)) => ctx.run("sessions.label_prompt", vec![]),
                Some(Item::Job(job)) => ctx.run(
                    "cmdline.prefill",
                    vec!["sessions rename".into(), job.id, String::new()],
                ),
                _ => ctx.notify(tr("that is for a job: choose one under Jobs on the host")),
            },
            KeyCode::Char(c @ ('i' | 'a' | 'f')) => return self.on_job(c, ctx),
            KeyCode::Char('F') => ctx.run("sessions.job_forget", vec!["--finished".into()]),
            KeyCode::Char('u') if self.view.server.is_some() => ctx.run("sessions.server_restart", Vec::new()),
            KeyCode::F(5) => ctx.run("sessions.refresh", Vec::new()),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn context_menu(&self) -> Vec<robotou_core::MenuItem> {
        if self.preview_id().is_some() {
            return Vec::new();
        }
        let mut menu = vec![
            menu_item("Enter", "show", OPEN),
            menu_item("x", "end…", "list.end"),
        ];
        match self.selected() {
            Some(Item::Job(job)) => {
                if job.running {
                    menu.push(menu_item("i", "interrupt", "list.key_i"));
                } else {
                    menu.push(menu_item("f", "forget", "list.key_f"));
                }
                menu.push(menu_item("a", "run again", "list.key_a"));
                menu.push(menu_item("F2", "rename…", "list.key_n"));
                menu.push(menu_item("Ctrl+C", "copy command", "list.key_c"));
            }
            Some(Item::Session(_)) => {
                menu.push(menu_item("F2", "Rename shared terminal…", "list.key_n"));
                menu.push(menu_item("i", "interrupt (Ctrl+C)", "list.key_i"));
                menu.push(menu_item("d", "detach other terminals", "list.key_d"));
            }
            Some(Item::Attached(row)) => {
                if row.restart.is_some() {
                    menu.push(menu_item("R", "restart", "list.key_R"));
                }
                menu.push(menu_item("Ctrl+C", "copy", "list.key_c"));
            }
            None => {}
        }
        menu.push(menu_item("Ctrl+F", "filter…", "list.key_/"));
        menu.push(menu_item("s", "sort jobs", "list.key_s"));
        menu.push(menu_item(
            "F",
            "forget this workspace's finished jobs",
            "list.key_F",
        ));
        menu.push(menu_item("o", "other workspaces' jobs", "list.key_o"));
        if self.browser.main_window() {
            menu.push(menu_item(
                "l",
                "Open local folder",
                "workspace.open_local_prompt",
            ));
        }
        menu.push(menu_item("n", "New terminal", "term.new"));
        if self.view.host_heading.is_some() {
            menu.push(menu_item("h", "Add from host", "sessions.host"));
        }
        if self.view.server.is_some() {
            menu.push(menu_item("u", "Safe restart", "sessions.server_restart"));
        }
        menu.push(menu_item("t", "Telnet / Serial", "sessions.devices"));
        menu.push(menu_item("F5", "refresh", "sessions.refresh"));
        menu
    }

    fn run_command(&mut self, id: &str, _args: &[String], ctx: &mut Ctx) -> bool {
        if matches!(id, "list.key_/" | "list.key_c") {
            let letter = if id == "list.key_/" { 'f' } else { 'c' };
            self.handle_key(
                KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL),
                ctx,
            );
            return true;
        }
        let key = match id {
            "list.key_n" => KeyCode::F(2),
            OPEN => KeyCode::Enter,
            "list.end" => KeyCode::Char('x'),
            _ => match id.strip_prefix("list.key_").and_then(|k| k.chars().next()) {
                Some(c) => KeyCode::Char(c),
                None => return false,
            },
        };
        if key == KeyCode::Enter {
            self.handle_key(enter(), ctx);
        } else {
            self.handle_key(KeyEvent::new(key, KeyModifiers::NONE), ctx);
        }
        true
    }

    fn tooltip(&self, _column: u16, row: u16) -> Option<Vec<String>> {
        if self.preview_id().is_some() {
            return None;
        }
        row_tip(
            &self.lines().0,
            &self.cursor,
            row.checked_sub(self.browser.height())?,
        )
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        // A question being asked takes keys, not clicks.
        if self.confirm.is_some() {
            return Handled::No;
        }
        let mut ev = ev;
        if self.browse_mouse(&mut ev, ctx) {
            return Handled::Yes;
        }
        if self.items().is_empty()
            && self.filter.is_empty()
            && ev.kind == MouseEventKind::Down(MouseButton::Left)
        {
            if let Some((_, _, command)) = self
                .empty_action_hits
                .iter()
                .find(|(row, columns, _)| ev.row == *row && columns.contains(&ev.column))
            {
                ctx.run(*command, Vec::new());
                return Handled::Yes;
            }
        }
        let rows = self.lines().1;
        let old = self.selected().and_then(|item| item.mark_key());
        let action = self.cursor.mouse(&ev, ctx.double_click(), &rows);
        if matches!(
            ev.kind,
            MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
        ) && action.is_some()
        {
            let key = self.selected().and_then(|item| item.mark_key());
            let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
            let shift = ev.modifiers.contains(KeyModifiers::SHIFT);
            if ev.kind == MouseEventKind::Down(MouseButton::Left) && ctrl {
                if let Some(key) = key {
                    self.marks.toggle(key);
                }
            } else if ev.kind == MouseEventKind::Down(MouseButton::Left) && shift {
                if let (Some(from), Some(to)) = (old, key) {
                    self.marks.range(&self.markable_keys(), &from, &to);
                }
            } else if ev.kind == MouseEventKind::Down(MouseButton::Left)
                || key.as_ref().is_none_or(|key| !self.marks.contains(key))
            {
                self.marks.clear();
            }
        }
        match action {
            Some(ListMouse::Activate) if ev.modifiers.is_empty() => self.handle_key(enter(), ctx),
            Some(_) => Handled::Yes,
            None => Handled::No,
        }
    }

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        match ev {
            PaneEvent::Sessions(view) => {
                // The highlight stays on the same row when the list changes under it.
                let was = self.selected().map(|item| item.key());
                self.view = Arc::clone(view);
                self.content.changed();
                let existing: std::collections::HashSet<String> = self
                    .all_markable_items()
                    .into_iter()
                    .filter_map(|item| item.mark_key())
                    .collect();
                self.marks.retain(|key| existing.contains(key));
                if let Some(at) =
                    was.and_then(|key| self.items().iter().position(|item| item.key() == key))
                {
                    self.cursor.selected = at;
                }
                // A row asked about that is gone, or a job that has ended, is not ended by a late
                // `y`.
                let still = match &self.confirm {
                    Some(Confirm::Session(row)) => self
                        .view
                        .rows
                        .iter()
                        .any(|r| r.place == row.place && r.session.name == row.session.name),
                    Some(Confirm::Job(job)) => self
                        .view
                        .jobs
                        .iter()
                        .flatten()
                        .any(|j| j.id == job.id && j.running),
                    Some(Confirm::Device(name)) => self
                        .view
                        .attached
                        .iter()
                        .any(|row| device(row) && &row.what == name),
                    Some(Confirm::Many { .. }) => true,
                    None => true,
                };
                if !still {
                    self.confirm = None;
                }
            }
            PaneEvent::SessionsEnded(keys) => {
                for key in keys {
                    self.marks.remove(key);
                }
            }
            _ => {}
        }
    }

    fn wants_esc(&self) -> bool {
        self.preview_id().is_none()
            && (self.filtering || !self.filter.is_empty() || !self.marks.is_empty())
    }

    fn esc_hint(&self) -> String {
        if self.filtering || !self.filter.is_empty() {
            t!("clear filter")
        } else {
            t!("clear marks")
        }
    }

    fn hints(&self) -> Vec<(String, String)> {
        if self.preview_id().is_some() {
            return vec![
                ("Enter".into(), "Switch workspace…".into()),
                ("←→".into(), "Running sessions".into()),
                ("F5".into(), "refresh".into()),
            ];
        }
        if self.filtering {
            return [("Enter", "keep filter"), ("Esc", "clear")]
                .iter()
                .map(|(key, label)| (key.to_string(), label.to_string()))
                .collect();
        }
        let keys: &[(&str, &str)] = match (&self.confirm, self.selected()) {
            (Some(_), _) => &[("y", "end it"), ("other", "keep")],
            (None, Some(Item::Session(_))) => &[
                ("Space", "mark"),
                ("Enter", "show"),
                ("F2", "shared name"),
                ("x", "end…"),
                ("i", "interrupt"),
                ("d", "detach others"),
                ("Ctrl+F", "filter"),
                ("F5", "refresh"),
            ],
            (None, Some(Item::Attached(row))) if device(&row) => &[
                ("Enter", "show"),
                ("R", "Reconnect"),
                ("x", "Close terminal"),
                ("F5", "refresh"),
            ],
            (None, Some(Item::Attached(_))) => {
                &[("R", "restart"), ("Ctrl+C", "copy"), ("Ctrl+F", "filter")]
            }
            (None, Some(Item::Job(job))) if job.running => &[
                ("Space", "mark"),
                ("Enter", "output"),
                ("x", "end…"),
                ("i", "interrupt"),
                ("a", "run again"),
                ("F2", "rename"),
                ("s", "sort"),
                ("Ctrl+F", "filter"),
            ],
            (None, Some(Item::Job(_))) => &[
                ("Space", "mark"),
                ("Enter", "output"),
                ("a", "run again"),
                ("f", "forget"),
                ("F", "forget finished"),
                ("F2", "rename"),
                ("s", "sort"),
                ("Ctrl+F", "filter"),
            ],
            _ => &[
                ("Enter", "show"),
                ("x", "end…"),
                ("F5", "refresh"),
                ("↑↓", "move"),
            ],
        };
        keys.iter()
            .copied()
            .chain(
                (self.confirm.is_none() && self.browser.main_window())
                    .then_some(("l", "Open local folder")),
            )
            .chain(self.confirm.is_none().then_some(("n", "New terminal")))
            .chain(self.confirm.is_none().then_some(("t", "Telnet / Serial")))
            .chain(
                self.confirm
                    .is_none()
                    .then_some(("o", "other workspaces' jobs")),
            )
            .chain(
                (self.confirm.is_none() && self.view.host_heading.is_some())
                    .then_some(("h", "Add from host")),
            )
            .chain(
                (self.confirm.is_none() && self.browser.multiple())
                    .then_some(("←→", "Running sessions")),
            )
            .chain(
                (self.confirm.is_none() && self.view.server.is_some())
                    .then_some(("u", "Safe restart")),
            )
            .map(|(key, label)| (key.to_string(), label.to_string()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::sessions::KeptSession;
    use robotou_core::Request;

    fn row(place: SessionPlace, name: &str, here: bool, clients: u32) -> SessionRow {
        SessionRow {
            place,
            session: KeptSession {
                name: name.into(),
                display_name: String::new(),
                clients,
                activity: 0,
                command: "bash".into(),
                dir: format!("/p/{name}"),
            },
            shown_here: here.then(|| format!("{name} tab")),
            idle: 90,
            old: false,
        }
    }

    fn pane() -> SessionsPane {
        let mut pane = SessionsPane::with_clipboard(Clipboard::internal_only());
        let view = SessionsView {
            local_heading: "This machine".into(),
            host_heading: Some("On the host".into()),
            rows: vec![
                row(SessionPlace::Host, "robotou-dev-p-00aa11bb", true, 1),
                row(SessionPlace::Local, "robotou-12345678-1", false, 0),
            ],
            ..SessionsView::default()
        };
        pane.handle_event(&PaneEvent::Sessions(Arc::new(view)), &mut Ctx::new());
        pane
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn runs(ctx: &mut Ctx) -> Vec<(String, Vec<String>)> {
        ctx.take_requests()
            .into_iter()
            .filter_map(|r| match r {
                Request::Run { command, args } => Some((command.to_string(), args)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn sessions_show_and_filter_the_label_but_keep_the_original_key() {
        let mut pane = pane();
        let mut item = row(SessionPlace::Local, "stable", false, 0);
        item.session.display_name = "构建 Kit".into();
        pane.view = Arc::new(SessionsView {
            rows: vec![item],
            local_heading: "Local".into(),
            ..Default::default()
        });
        pane.filter = "kit".into();
        let (lines, at) = pane.lines();
        assert_eq!(at.len(), 1);
        let text = lines[at[0]].to_string();
        assert!(
            text.starts_with("└─ >_ 构建 Kit")
                && text.contains("○ detached")
                && text.contains("stable")
        );
        assert_eq!(
            Item::Session(pane.view.rows[0].clone()).key(),
            "s local stable"
        );
    }

    #[test]
    fn sessions_here_come_first_then_the_hosts() {
        let pane = pane();
        let (lines, at) = pane.lines();
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert_eq!(at.len(), 2);
        assert!(text[at[0]].contains("robotou-12345678-1"), "{text:#?}");
        assert!(text[at[0]].contains("○ detached"), "{text:#?}");
        assert!(text[at[1]].contains("● here "), "{text:#?}");
        assert!(
            text[at[1]].contains("  1m") && text[at[1]].contains("  bash"),
            "{text:#?}"
        );
        assert!(
            text[at[1]].contains("/p/robotou-dev-p-00aa11bb"),
            "{text:#?}"
        );
    }

    #[test]
    fn enter_shows_and_x_ends_only_after_y() {
        let mut pane = pane();
        let mut ctx = Ctx::new();
        pane.handle_key(key(KeyCode::Down), &mut ctx);
        pane.handle_key(key(KeyCode::Enter), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            [(
                "sessions.show".to_string(),
                vec!["host".to_string(), "robotou-dev-p-00aa11bb".to_string()]
            )]
        );

        // x asks, naming the folder; anything but y keeps it.
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        let (lines, _) = pane.lines();
        assert!(lines[0].to_string().contains("y ends it"), "{lines:?}");
        assert!(
            lines[1].to_string().contains("robotou-dev-p-00aa11bb")
                && lines[2]
                    .to_string()
                    .contains("in /p/robotou-dev-p-00aa11bb"),
            "{lines:?}"
        );
        pane.handle_key(key(KeyCode::Char('n')), &mut ctx);
        assert!(runs(&mut ctx).is_empty());
        assert!(pane.confirm.is_none());

        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('y')), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            [(
                "sessions.end".to_string(),
                vec!["host".to_string(), "robotou-dev-p-00aa11bb".to_string()]
            )]
        );
    }

    #[test]
    fn a_session_gone_before_y_is_not_ended() {
        let mut pane = pane();
        let mut ctx = Ctx::new();
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        assert!(pane.confirm.is_some());
        let empty = SessionsView {
            local_heading: "This machine".into(),
            ..SessionsView::default()
        };
        pane.handle_event(&PaneEvent::Sessions(Arc::new(empty)), &mut ctx);
        assert!(pane.confirm.is_none());
    }

    #[test]
    fn click_selects_a_session_and_a_double_click_shows_it() {
        let mut pane = pane();
        let (_, at) = pane.lines();
        let mut ctx = Ctx::new();
        assert_eq!(
            pane.handle_mouse(crate::panes::list::click_at(at[1] as u16), &mut ctx),
            Handled::Yes
        );
        assert_eq!(pane.cursor.selected, 1);
        ctx.set_double_click(true);
        pane.handle_mouse(crate::panes::list::click_at(at[0] as u16), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            [(
                "sessions.show".into(),
                vec!["local".into(), "robotou-12345678-1".into()]
            )]
        );
        // While asking whether to end one, clicks do nothing.
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        assert_eq!(
            pane.handle_mouse(crate::panes::list::click_at(at[1] as u16), &mut ctx),
            Handled::No
        );
        assert_eq!(pane.cursor.selected, 0);
    }

    #[test]
    fn device_rows_show_reconnect_and_confirm_close_without_running_job_commands() {
        let mut pane = SessionsPane::with_clipboard(Clipboard::internal_only());
        let name = "Serial · Console".to_owned();
        let id = format!("device\t{name}");
        let view = SessionsView {
            attached: vec![AttachedRow {
                kind: "Device terminal".into(),
                what: name.clone(),
                state: "disconnected".into(),
                restart: Some(id.clone()),
            }],
            ..SessionsView::default()
        };
        let mut ctx = Ctx::new();
        pane.handle_event(&PaneEvent::Sessions(Arc::new(view)), &mut ctx);
        for code in [
            KeyCode::Char('t'),
            KeyCode::Enter,
            KeyCode::Char('R'),
            KeyCode::Char('x'),
            KeyCode::Char('n'),
        ] {
            pane.handle_key(key(code), &mut ctx);
        }
        assert_eq!(
            runs(&mut ctx),
            [
                ("sessions.devices".into(), vec![]),
                ("sessions.device_show".into(), vec![name.clone()]),
                ("sessions.restart".into(), vec![id])
            ]
        );
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('y')), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            [("sessions.device_close".into(), vec![name])]
        );
    }

    fn job(id: &str, running: bool) -> JobRow {
        JobRow {
            id: id.into(),
            name: format!("agent: make {id}"),
            command: format!("make {id}"),
            dir: "/srv/p".into(),
            state: if running { "running" } else { "failed 2" }.into(),
            running,
            failed: !running,
            age: 60,
            duration: 30,
            output: 2048,
            cpu: running.then_some(12),
            memory: running.then_some(3 * 1024 * 1024),
            other: false,
        }
    }

    fn with_jobs() -> SessionsPane {
        let mut pane = pane();
        let view = SessionsView {
            jobs: Some(vec![job("j1", true), job("j2", false)]),
            attached: vec![AttachedRow {
                kind: "language server".into(),
                what: "rust · /srv/p".into(),
                state: "running".into(),
                restart: Some("lsp\trust\t/srv/p".into()),
            }],
            ..(*pane.view).clone()
        };
        pane.handle_event(&PaneEvent::Sessions(Arc::new(view)), &mut Ctx::new());
        pane
    }

    #[test]
    fn jobs_and_attached_programs_follow_the_sessions() {
        let pane = with_jobs();
        let (lines, at) = pane.lines();
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(at.len(), 5);
        assert!(text[at[2]].contains("running") && text[at[2]].contains("make j1"));
        assert!(text[at[3]].contains("failed 2") && text[at[3]].contains("2.0 KiB"));
        assert!(text[at[4]].contains("language server") && text[at[4]].contains("rust"));
        assert!(
            text.iter().any(|l| l.starts_with("▾ Jobs on the host")),
            "{text:?}"
        );
        assert!(text
            .iter()
            .any(|l| l.starts_with("▾ Attached while connected")));
    }

    #[test]
    fn a_running_job_is_shown_interrupted_and_ended_after_y() {
        let mut pane = with_jobs();
        let mut ctx = Ctx::new();
        pane.cursor.selected = 2;
        pane.handle_key(key(KeyCode::Enter), &mut ctx);
        pane.handle_key(key(KeyCode::Char('i')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('a')), &mut ctx);
        // Not forgotten while it runs.
        pane.handle_key(key(KeyCode::Char('f')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('y')), &mut ctx);
        let id = || vec!["j1".to_string()];
        assert_eq!(
            runs(&mut ctx),
            [
                ("sessions.job_show".into(), id()),
                ("sessions.job_interrupt".into(), id()),
                ("sessions.job_again".into(), id()),
                ("sessions.job_end".into(), id()),
            ]
        );
        // Its command is copied.
        pane.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut ctx,
        );
        assert_eq!(pane.clipboard.get().as_deref(), Some("make j1"));
    }

    #[test]
    fn a_finished_job_is_forgotten_not_ended() {
        let mut pane = with_jobs();
        let mut ctx = Ctx::new();
        pane.cursor.selected = 3;
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        assert!(pane.confirm.is_none());
        pane.handle_key(key(KeyCode::Char('i')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('f')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('F')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('o')), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            [
                ("sessions.job_forget".into(), vec!["j2".to_string()]),
                ("sessions.job_forget".into(), vec!["--finished".to_string()]),
                ("sessions.others".into(), vec![]),
            ]
        );
    }

    #[test]
    fn a_job_that_ends_before_y_is_not_ended_and_the_highlight_follows_it() {
        let mut pane = with_jobs();
        let mut ctx = Ctx::new();
        pane.cursor.selected = 2;
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        // j1 has ended, and a new job came first.
        let mut view = (*pane.view).clone();
        view.jobs = Some(vec![job("j3", true), job("j1", false), job("j2", false)]);
        pane.handle_event(&PaneEvent::Sessions(Arc::new(view)), &mut ctx);
        assert!(pane.confirm.is_none());
        assert_eq!(pane.cursor.selected, 3);
        pane.handle_key(key(KeyCode::Char('y')), &mut ctx);
        assert!(runs(&mut ctx).is_empty());
    }

    #[test]
    fn files_keys_mark_sessions_and_jobs_and_marks_follow_refreshes() {
        let mut pane = with_jobs();
        let mut ctx = Ctx::new();
        pane.handle_key(key(KeyCode::Char(' ')), &mut ctx);
        assert_eq!(pane.marks.len(), 1);
        assert_eq!(pane.cursor.selected, 1);
        pane.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT), &mut ctx);
        assert!(pane.marks.len() >= 2);
        pane.handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            &mut ctx,
        );
        assert_eq!(pane.marks.len(), 4, "attached programs cannot be ended");
        assert!(pane.title().contains("4 marked"));

        let mut view = (*pane.view).clone();
        view.rows.pop();
        pane.handle_event(&PaneEvent::Sessions(Arc::new(view)), &mut ctx);
        assert_eq!(pane.marks.len(), 3);
        pane.handle_key(key(KeyCode::Esc), &mut ctx);
        assert!(pane.marks.is_empty());
    }

    #[test]
    fn session_marking_mouse_matches_the_files_list() {
        let mut pane = pane();
        let (_, at) = pane.lines();
        let mut ctx = Ctx::new();
        let mut ctrl_click =
            crate::panes::list::mouse_at(MouseEventKind::Down(MouseButton::Left), at[0] as u16);
        ctrl_click.modifiers = KeyModifiers::CONTROL;
        pane.handle_mouse(ctrl_click, &mut ctx);
        assert_eq!(pane.marks.len(), 1);
        let mut shift_click =
            crate::panes::list::mouse_at(MouseEventKind::Down(MouseButton::Left), at[1] as u16);
        shift_click.modifiers = KeyModifiers::SHIFT;
        pane.handle_mouse(shift_click, &mut ctx);
        assert_eq!(pane.marks.len(), 2);
        pane.handle_mouse(crate::panes::list::click_at(at[0] as u16), &mut ctx);
        assert!(pane.marks.is_empty());
    }

    #[test]
    fn a_successfully_ended_job_loses_its_mark_even_when_its_row_stays() {
        let mut pane = with_jobs();
        pane.marks.set(["j j1".to_string()], None);
        let mut view = (*pane.view).clone();
        view.jobs.as_mut().unwrap()[0].running = false;
        pane.handle_event(&PaneEvent::Sessions(Arc::new(view)), &mut Ctx::new());
        assert!(pane.marks.contains(&"j j1".to_string()));

        pane.handle_event(
            &PaneEvent::SessionsEnded(vec!["j j1".to_string()]),
            &mut Ctx::new(),
        );

        assert!(!pane.marks.contains(&"j j1".to_string()));
        assert!(pane
            .view
            .jobs
            .iter()
            .flatten()
            .any(|job| job.id == "j1" && !job.running));
    }

    #[test]
    fn one_question_names_all_marks_and_changed_marks_end_nothing() {
        let mut pane = with_jobs();
        let mut ctx = Ctx::new();
        pane.handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            &mut ctx,
        );
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        assert!(pane.lines().0[0].to_string().contains("4 marked"));
        pane.marks.toggle("j j1".into());
        pane.handle_key(key(KeyCode::Char('y')), &mut ctx);
        let requests = ctx.take_requests();
        assert!(requests
            .iter()
            .all(|request| !matches!(request, Request::Run { .. })));
        assert!(requests.iter().any(
            |request| matches!(request, Request::Notify(text) if text.contains("marks changed"))
        ));
    }

    #[test]
    fn marked_end_is_one_batch_command() {
        let mut pane = pane();
        let mut ctx = Ctx::new();
        pane.handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            &mut ctx,
        );
        pane.handle_key(key(KeyCode::Char('x')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('y')), &mut ctx);
        let requests = runs(&mut ctx);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "sessions.end_many");
        assert_eq!(requests[0].1.len(), 2);
    }

    #[test]
    fn an_open_sessions_filter_dispatches_bindings_before_list_keys() {
        let mut app = crate::app::App::new_default();
        let id = app.focused_id();
        let mut sessions = pane();
        sessions.filtering = true;
        sessions.filter = "seed".into();
        app.panes.insert(id, Box::new(sessions));
        app.keymap
            .merge_toml("[[bind]]\nkey='ctrl+y'\ncommand='palette.open'")
            .unwrap();

        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
        assert!(matches!(app.mode, crate::modes::Mode::Palette(_)));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, crate::modes::Mode::Palette(_)));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(crate::tests::screen(&mut app).contains("/ seed"));

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(crate::tests::screen(&mut app).contains("/ seedx"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!crate::tests::screen(&mut app).contains("/ seedx"));
    }

    #[test]
    fn the_menu_keys_reach_the_pane() {
        let mut pane = with_jobs();
        let mut ctx = Ctx::new();
        pane.cursor.selected = 2;
        let ids: Vec<String> = pane
            .context_menu()
            .into_iter()
            .map(|m| m.command.to_string())
            .collect();
        assert!(ids.iter().any(|id| id == "list.key_i"), "{ids:?}");
        assert!(pane.run_command("list.key_i", &[], &mut ctx));
        assert_eq!(
            runs(&mut ctx),
            [("sessions.job_interrupt".into(), vec!["j1".to_string()])]
        );
    }

    fn texts(pane: &SessionsPane) -> Vec<String> {
        pane.lines()
            .0
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn a_running_job_shows_what_it_uses_and_the_tab_marks_unseen_ends() {
        let mut pane = with_jobs();
        let text = texts(&pane);
        let (_, at) = pane.lines();
        assert!(
            text[at[2]].contains("12%") && text[at[2]].contains("3.0 MiB"),
            "{text:?}"
        );
        assert!(!text[at[3]].contains('%'), "an ended one uses nothing");
        assert_eq!(pane.title(), "Sessions");
        let view = SessionsView {
            unseen: 2,
            ..(*pane.view).clone()
        };
        pane.handle_event(&PaneEvent::Sessions(Arc::new(view)), &mut Ctx::new());
        assert_eq!(pane.title(), "Sessions •2");
    }

    #[test]
    fn typing_after_ctrl_f_filters_every_group_and_esc_clears_it() {
        let mut pane = with_jobs();
        let mut ctx = Ctx::new();
        pane.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            &mut ctx,
        );
        for c in "J2".chars() {
            pane.handle_key(key(KeyCode::Char(c)), &mut ctx);
        }
        // Keys go to the filter, not to the rows' actions.
        assert!(runs(&mut ctx).is_empty());
        assert_eq!(pane.items().len(), 1);
        assert!(matches!(&pane.items()[0], Item::Job(j) if j.id == "j2"));
        assert!(texts(&pane).iter().any(|l| l == "/ J2▏"));
        pane.handle_key(key(KeyCode::Enter), &mut ctx);
        assert!(texts(&pane).iter().any(|l| l == "/ J2"));
        // Now keys act on the rows again.
        pane.handle_key(key(KeyCode::Char('a')), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            [("sessions.job_again".into(), vec!["j2".to_string()])]
        );
        pane.handle_key(key(KeyCode::Esc), &mut ctx);
        assert_eq!(pane.items().len(), 5);
    }

    #[test]
    fn s_sorts_the_jobs_and_says_how() {
        let mut pane = with_jobs();
        let mut ctx = Ctx::new();
        let ids = |pane: &SessionsPane| -> Vec<String> {
            pane.jobs().iter().map(|j| j.id.clone()).collect()
        };
        assert_eq!(ids(&pane), ["j1", "j2"]);
        let mut view = (*pane.view).clone();
        view.jobs.as_mut().unwrap()[1].output = 1 << 20;
        pane.handle_event(&PaneEvent::Sessions(Arc::new(view)), &mut ctx);
        // Name, running first, CPU, memory, then output.
        for _ in 0..5 {
            pane.handle_key(key(KeyCode::Char('s')), &mut ctx);
        }
        assert_eq!(pane.sort, JobSort::Output);
        assert_eq!(ids(&pane), ["j2", "j1"]);
        assert!(texts(&pane)
            .iter()
            .any(|l| l.starts_with("▾ Jobs on the host · by output")));
        pane.handle_key(key(KeyCode::Char('s')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('s')), &mut ctx);
        assert_eq!(pane.sort, JobSort::Newest);
    }

    #[test]
    fn a_session_is_interrupted_or_detached_a_job_renamed_and_a_server_restarted() {
        let mut pane = with_jobs();
        let mut ctx = Ctx::new();
        pane.cursor.selected = 0;
        pane.handle_key(key(KeyCode::Char('i')), &mut ctx);
        pane.handle_key(key(KeyCode::Char('d')), &mut ctx);
        pane.cursor.selected = 2;
        pane.handle_key(key(KeyCode::F(2)), &mut ctx);
        pane.cursor.selected = 4;
        pane.handle_key(key(KeyCode::Char('R')), &mut ctx);
        let session = || vec!["local".to_string(), "robotou-12345678-1".to_string()];
        assert_eq!(
            runs(&mut ctx),
            [
                ("sessions.interrupt".into(), session()),
                ("sessions.detach".into(), session()),
                (
                    "cmdline.prefill".into(),
                    vec!["sessions rename".into(), "j1".into(), String::new()]
                ),
                (
                    "sessions.restart".into(),
                    vec!["lsp\trust\t/srv/p".to_string()]
                ),
            ]
        );
    }

    #[test]
    fn safe_restart_button_and_key_agree_and_respect_filter_input() {
        let mut p = pane();
        Arc::make_mut(&mut p.view).server = Some("Running 0.10.4 · Installed 0.10.5".into());
        let mut ctx = Ctx::new();
        for width in [1, 24, 96] {
            let area = Rect::new(0, 0, width, 7);
            p.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
            let mut click = crate::panes::list::click_at(0);
            click.column = width - 1;
            p.handle_mouse(click, &mut ctx);
            assert_eq!(
                runs(&mut ctx),
                vec![("sessions.server_restart".into(), vec![])]
            );
        }
        p.handle_key(key(KeyCode::Char('u')), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            vec![("sessions.server_restart".into(), vec![])]
        );
        p.filtering = true;
        p.handle_key(key(KeyCode::Char('u')), &mut ctx);
        assert_eq!(p.filter, "u");
        assert!(runs(&mut ctx).is_empty());
    }

    #[test]
    fn host_picker_is_only_offered_in_remote_sessions_and_never_while_filtering() {
        let mut p = pane();
        let mut ctx = Ctx::new();
        assert!(p.hints().iter().any(|(key, _)| key == "h"));
        p.handle_key(key(KeyCode::Char('h')), &mut ctx);
        assert_eq!(runs(&mut ctx), vec![("sessions.host".into(), vec![])]);
        p.filtering = true;
        p.handle_key(key(KeyCode::Char('h')), &mut ctx);
        assert_eq!(p.filter, "h");
        assert!(runs(&mut ctx).is_empty());
        p.filtering = false;
        p.handle_event(
            &PaneEvent::Sessions(Arc::new(SessionsView::default())),
            &mut ctx,
        );
        assert!(!p.hints().iter().any(|(key, _)| key == "h"));
        p.handle_key(key(KeyCode::Char('h')), &mut ctx);
        assert!(runs(&mut ctx).is_empty());
    }

    #[test]
    fn manager_actions_have_distinct_keys_and_are_hidden_where_required() {
        let mut p = pane();
        p.set_workspaces(1, &[], true);
        let mut ctx = Ctx::new();
        for code in ['l', 'n', 't', 'h', 'o'] {
            p.handle_key(key(KeyCode::Char(code)), &mut ctx);
        }
        assert_eq!(
            runs(&mut ctx),
            [
                ("workspace.open_local_prompt".into(), vec![]),
                ("term.new".into(), vec![]),
                ("sessions.devices".into(), vec![]),
                ("sessions.host".into(), vec![]),
                ("sessions.others".into(), vec![]),
            ]
        );

        let menu = p.context_menu();
        let keys: Vec<_> = menu.iter().map(|item| item.key.as_str()).collect();
        let unique: std::collections::HashSet<_> = keys.iter().copied().collect();
        assert_eq!(keys.len(), unique.len(), "duplicate menu keys: {keys:?}");
        assert_eq!(menu[0].key, "Enter");
        assert_eq!(menu[0].command.as_str(), OPEN);

        p.set_workspaces(1, &[], false);
        assert!(!p.hints().iter().any(|(key, _)| key == "l"));
        assert!(!p.context_menu().iter().any(|item| item.key == "l"));
        p.handle_key(key(KeyCode::Char('l')), &mut ctx);
        assert!(runs(&mut ctx).is_empty());
    }

    #[test]
    fn empty_and_filtered_empty_states_have_the_promised_actions() {
        let mut p = SessionsPane::with_clipboard(Clipboard::internal_only());
        p.set_workspaces(1, &[], true);
        p.view = Arc::new(SessionsView {
            local_heading: "This machine".into(),
            local_note: Some("local server unavailable".into()),
            host_heading: Some("On the host".into()),
            host_note: Some("host connection failed".into()),
            jobs: Some(Vec::new()),
            jobs_note: Some("jobs are loading".into()),
            ..SessionsView::default()
        });
        let text = texts(&p);
        assert!(text.iter().any(|line| line.starts_with("▾ This machine")));
        assert!(text.iter().any(|line| line == "  local server unavailable"));
        assert!(text.iter().any(|line| line.starts_with("▾ On the host")));
        assert!(text.iter().any(|line| line == "  host connection failed"));
        assert!(text
            .iter()
            .any(|line| line.starts_with("▾ Jobs on the host")));
        assert!(text.iter().any(|line| line == "  jobs are loading"));
        assert_eq!(
            &text[text.len() - 2..],
            ["[l Open local folder]", "[n New terminal]"]
        );
        assert_eq!(
            text.iter()
                .filter(|line| line.as_str() == "[l Open local folder]")
                .count(),
            1
        );
        assert_eq!(
            text.iter()
                .filter(|line| line.as_str() == "[n New terminal]")
                .count(),
            1
        );

        for (width, expected) in [(40, "[l Open local folder]"), (10, "[l Open]")] {
            let area = Rect::new(0, 0, width, 8);
            let mut screen = Buffer::empty(area);
            p.render(area, &mut screen, true, &mut Vec::new());
            let top: String = (0..width).map(|x| screen[(x, 0)].symbol()).collect();
            assert!(top.contains(expected), "{width}: {top:?}");
            let mut ctx = Ctx::new();
            p.handle_mouse(crate::panes::list::click_at(0), &mut ctx);
            assert_eq!(
                runs(&mut ctx),
                [("workspace.open_local_prompt".into(), vec![])]
            );
            p.handle_mouse(crate::panes::list::click_at(1), &mut ctx);
            p.handle_mouse(crate::panes::list::click_at(2), &mut ctx);
            assert!(
                runs(&mut ctx).is_empty(),
                "clipped actions are not clickable"
            );
        }

        let area = Rect::new(0, 0, 12, 14);
        p.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
        let text = texts(&p);
        let open = text
            .iter()
            .position(|line| line == "[l Open local folder]")
            .unwrap() as u16
            + p.browser.height();
        let terminal = text
            .iter()
            .position(|line| line == "[n New terminal]")
            .unwrap() as u16
            + p.browser.height();
        let mut ctx = Ctx::new();
        p.handle_mouse(crate::panes::list::click_at(open), &mut ctx);
        p.handle_mouse(crate::panes::list::click_at(terminal), &mut ctx);
        assert_eq!(
            runs(&mut ctx),
            [
                ("workspace.open_local_prompt".into(), vec![]),
                ("term.new".into(), vec![]),
            ]
        );

        p.filter = "missing".into();
        let filtered = texts(&p);
        assert!(filtered
            .iter()
            .any(|line| line == "  local server unavailable"));
        assert!(filtered
            .iter()
            .any(|line| line == "  host connection failed"));
        assert!(filtered.iter().any(|line| line == "  jobs are loading"));
        assert_eq!(
            filtered.last().unwrap(),
            "No matches. Esc clears the filter."
        );
        assert!(!filtered.iter().any(|line| line == "[n New terminal]"));
    }
}

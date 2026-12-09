//! The Sessions tab (`sessions`, ≡ → Terminal sessions): what robotou keeps for the workspace.
//! Its kept terminal sessions, here and on its host, with whether a terminal shows them,
//! how long they have been idle, the program in front and the folder; its kept jobs on the host
//! (M8-5c), with how they stand, how long they ran and how much they wrote; and what runs for it
//! while connected (language servers, the debugger, port forwards). Enter shows a session in the
//! terminal panel or a job's output in an editor tab; `x` ends one after asking; on a job `i`
//! interrupts it, `a` runs it again, `c` copies its command, `f` forgets it (`F`: every finished
//! one); `o` lists other workspaces' jobs too; `r` lists again. The app keeps the list up to date.

use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::cells;
use robotou_core::clipboard::Clipboard;
use robotou_core::i18n::{pad, tr};
use robotou_core::sessions::{
    short_duration, short_size, AttachedRow, JobRow, SessionPlace, SessionRow, SessionsView,
};
use robotou_core::t;
use robotou_core::{is_text_field_key, Ctx, Handled, Pane, PaneEvent, PaneKind};

use super::list::{enter, menu_item, render_rows, row_tip, set_first, ListCursor, ListMouse, OPEN};

/// A row that can be selected.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    Session(SessionRow),
    Job(JobRow),
    Attached(AttachedRow),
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
}

/// What `x` asked to end, waiting for `y`.
#[derive(Debug, Clone)]
enum Confirm {
    Session(SessionRow),
    Job(JobRow),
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

/// The Sessions tab.
pub struct SessionsPane {
    view: Arc<SessionsView>,
    cursor: ListCursor,
    confirm: Option<Confirm>,
    clipboard: Clipboard,
    /// Only rows holding this text (any case) are shown.
    filter: String,
    /// Keys go to the filter (after `/`, until Enter or Esc).
    filtering: bool,
    sort: JobSort,
    content: robotou_core::scrollbar::ScrollContent,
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
            view: Arc::default(),
            cursor: ListCursor::default(),
            confirm: None,
            clipboard,
            filter: String::new(),
            filtering: false,
            sort: JobSort::default(),
            content: robotou_core::scrollbar::ScrollContent::new(),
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
            .filter(|r| self.passes(&[&r.session.name, &r.session.command, &r.session.dir]))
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

    /// The lines drawn, and the line of each row (in [`SessionsPane::items`] order).
    fn lines(&self) -> (Vec<Line<'static>>, Vec<usize>) {
        let bold = Style::default().add_modifier(Modifier::BOLD);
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
                lines.push(Line::raw(""));
            }
            lines.push(Line::styled(heading.clone(), bold));
            let rows = self.sessions_at(place);
            if let Some(note) = note {
                lines.push(Line::styled(format!("  {note}"), dim));
            } else if rows.is_empty() {
                lines.push(Line::styled(format!("  {}", tr("no sessions")), dim));
            }
            let width = rows
                .iter()
                .map(|r| cells::width(&r.session.name))
                .max()
                .unwrap_or(0);
            for row in rows {
                at.push(lines.len());
                lines.push(session_line(row, width));
            }
        }
        if self.view.jobs.is_some() {
            let jobs = self.jobs();
            lines.push(Line::raw(""));
            let mut heading = match (self.view.host_heading.is_some(), self.view.others) {
                (true, true) => t!("Jobs on the host · all workspaces"),
                (true, false) => t!("Jobs on the host"),
                (false, true) => t!("Jobs · all workspaces"),
                (false, false) => t!("Jobs"),
            };
            if self.sort != JobSort::Newest {
                heading = format!("{heading} · {}", self.sort.word());
            }
            lines.push(Line::styled(heading, bold));
            if let Some(note) = &self.view.jobs_note {
                lines.push(Line::styled(format!("  {note}"), dim));
            } else if jobs.is_empty() {
                lines.push(Line::styled(format!("  {}", tr("no jobs")), dim));
            }
            let width = jobs
                .iter()
                .map(|j| cells::width(&j.name))
                .max()
                .unwrap_or(0)
                .min(32);
            for job in jobs {
                at.push(lines.len());
                lines.push(job_line(job, width));
            }
        }
        let attached = self.attached();
        if !attached.is_empty() {
            lines.push(Line::raw(""));
            lines.push(Line::styled(tr("Attached while connected"), bold));
            for row in attached {
                at.push(lines.len());
                lines.push(attached_line(row));
            }
        }
        (lines, at)
    }

    /// `y` or another key after `x`.
    fn answer(&mut self, confirm: Confirm, key: &KeyEvent, ctx: &mut Ctx) {
        let yes = key.code == KeyCode::Char('y') && key.modifiers == KeyModifiers::NONE;
        match (confirm, yes) {
            (Confirm::Session(row), true) => ctx.run(
                "sessions.end",
                vec![row.place.word().into(), row.session.name.clone()],
            ),
            (Confirm::Session(row), false) => {
                ctx.notify(t!("{name} keeps running", name = row.session.name))
            }
            (Confirm::Job(job), true) => ctx.run("sessions.job_end", vec![job.id]),
            (Confirm::Job(job), false) => ctx.notify(t!("{name} keeps running", name = job.name)),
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
                tr("End this session? y ends it, other keys keep it"),
                row.session.name.clone(),
                detail,
            )
        }
        Confirm::Job(job) => (
            tr("End this job? y ends it (made to after 5 s), other keys keep it"),
            job.name.clone(),
            t!(
                "running {command} in {dir}",
                command = job.command,
                dir = job.dir
            ),
        ),
    };
    lines.push(Line::styled(question, ask));
    lines.push(Line::styled(format!("  {name}"), ask));
    lines.push(Line::styled(
        format!("  {detail}"),
        Style::default().fg(Color::Yellow),
    ));
    lines.push(Line::raw(""));
}

/// One session, the short facts first so a narrow tab still shows them: a dot (green: shown
/// here; yellow: only in another terminal; grey: in none), who shows it, how long it has been
/// idle, the program in front, then its name and folder.
fn session_line(row: &SessionRow, width: usize) -> Line<'static> {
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
    let mut spans = vec![
        Span::styled(format!("  {dot} "), Style::default().fg(color)),
        Span::raw(format!("{} ", pad(&shown, 13))),
        Span::styled(format!("{:>4}  ", short_duration(row.idle)), dim),
        Span::styled(
            format!("{:<8} ", row.session.command),
            Style::default().fg(Color::Cyan),
        ),
        Span::raw(format!("{}  ", pad(&row.session.name, width))),
        Span::styled(row.session.dir.clone(), dim),
    ];
    if row.old {
        spans.push(Span::styled(
            format!("  {}", tr("old name: nothing reattaches it")),
            Style::default().fg(Color::Yellow),
        ));
    }
    Line::from(spans)
}

/// One job: a mark (green: running; red: failed; grey: done), how it stands, how long it ran
/// and when it started, how much it wrote, its name, command and folder.
fn job_line(job: &JobRow, width: usize) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let (mark, color) = if job.running {
        ("●", Color::Green)
    } else if job.failed {
        ("✗", Color::Red)
    } else {
        ("✓", Color::DarkGray)
    };
    let mut spans = vec![
        Span::styled(format!("  {mark} "), Style::default().fg(color)),
        Span::styled(
            format!("{} ", pad(&job.state, 13)),
            Style::default().fg(color),
        ),
        // How long it ran, and when it started.
        Span::styled(
            format!(
                "{:>4} · {} ",
                short_duration(job.duration),
                pad(&t!("{age} ago", age = short_duration(job.age)), 8)
            ),
            dim,
        ),
        Span::styled(format!("{:>9}  ", short_size(job.output)), dim),
        // What it uses, while it runs.
        Span::styled(
            format!(
                "{:>5} {:>9}  ",
                job.cpu.map(|c| format!("{c}%")).unwrap_or_default(),
                job.memory.map(short_size).unwrap_or_default()
            ),
            Style::default().fg(Color::Magenta),
        ),
        Span::raw(format!("{}  ", pad(&job.name, width))),
    ];
    // Before the command and folder, which can be long.
    if job.other {
        spans.push(Span::styled(
            format!("{}  ", tr("another workspace")),
            Style::default().fg(Color::Yellow),
        ));
    }
    spans.push(Span::styled(
        job.command.clone(),
        Style::default().fg(Color::Cyan),
    ));
    spans.push(Span::styled(format!("  {}", job.dir), dim));
    Line::from(spans)
}

/// One program kept while connected.
fn attached_line(row: &AttachedRow) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    Line::from(vec![
        Span::styled("  · ", dim),
        Span::raw(format!("{} ", pad(&row.kind, 16))),
        Span::styled(format!("{} ", pad(&row.state, 13)), dim),
        Span::raw(row.what.clone()),
    ])
}

impl Pane for SessionsPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Sessions
    }

    fn title(&self) -> String {
        // A mark for jobs that ended unseen.
        match self.view.unseen {
            0 => t!("Sessions"),
            n => format!("{} •{n}", t!("Sessions")),
        }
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
        let (lines, at) = self.lines();
        if at.is_empty() {
            Paragraph::new(lines).render(area, screen);
            return;
        }
        self.cursor.clamp(at.len());
        let total = lines.len();
        let position =
            robotou_core::ScrollPosition::new(total, area.height as usize, self.cursor.top);
        let content = robotou_core::scrollbar::content_area(area, position.total > position.shown);
        render_rows(
            content,
            screen,
            lines,
            at[self.cursor.selected],
            &mut self.cursor,
        );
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
        let count = self.items().len();
        if self.cursor.handle_key(&key, count) {
            return Handled::Yes;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Handled::No;
        }
        match key.code {
            KeyCode::Enter => match self.selected() {
                Some(Item::Session(row)) => ctx.run(
                    "sessions.show",
                    vec![row.place.word().into(), row.session.name],
                ),
                Some(Item::Job(job)) => ctx.run("sessions.job_show", vec![job.id]),
                Some(Item::Attached(row)) => {
                    ctx.notify(t!("{kind}: {state}", kind = row.kind, state = row.state))
                }
                None => {}
            },
            KeyCode::Char('x') | KeyCode::Delete => match self.selected() {
                Some(Item::Session(row)) => self.confirm = Some(Confirm::Session(row)),
                Some(Item::Job(job)) if job.running => self.confirm = Some(Confirm::Job(job)),
                Some(Item::Job(job)) => {
                    ctx.notify(t!("{name} has ended: f forgets it", name = job.name))
                }
                Some(Item::Attached(_)) => ctx.notify(tr(
                    "it ends with the connection; R restarts a language server, and each has its own command (lsp, debug, ports)",
                )),
                None => {}
            },
            KeyCode::Char('/') => {
                self.filtering = true;
                self.cursor.selected = 0;
            }
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.cursor.selected = 0;
            }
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
            KeyCode::Char('n') => match self.selected() {
                Some(Item::Job(job)) => ctx.run(
                    "cmdline.prefill",
                    vec!["sessions rename".into(), job.id, String::new()],
                ),
                _ => ctx.notify(tr("that is for a job: choose one under Jobs on the host")),
            },
            KeyCode::Char(c @ ('i' | 'a' | 'c' | 'f')) => return self.on_job(c, ctx),
            KeyCode::Char('F') => ctx.run("sessions.job_forget", vec!["--finished".into()]),
            KeyCode::Char('o') => ctx.run("sessions.others", Vec::new()),
            KeyCode::Char('r') => ctx.run("sessions.refresh", Vec::new()),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn context_menu(&self) -> Vec<robotou_core::MenuItem> {
        let mut menu = vec![
            menu_item("o", "show", OPEN),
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
                menu.push(menu_item("n", "rename…", "list.key_n"));
                menu.push(menu_item("c", "copy command", "list.key_c"));
            }
            Some(Item::Session(_)) => {
                menu.push(menu_item("i", "interrupt (Ctrl+C)", "list.key_i"));
                menu.push(menu_item("d", "detach other terminals", "list.key_d"));
            }
            Some(Item::Attached(row)) => {
                if row.restart.is_some() {
                    menu.push(menu_item("R", "restart", "list.key_R"));
                }
                menu.push(menu_item("c", "copy", "list.key_c"));
            }
            None => {}
        }
        menu.push(menu_item("/", "filter…", "list.key_/"));
        menu.push(menu_item("s", "sort jobs", "list.key_s"));
        menu.push(menu_item(
            "F",
            "forget this workspace's finished jobs",
            "list.key_F",
        ));
        menu.push(menu_item("w", "other workspaces' jobs", "list.key_o"));
        menu.push(menu_item("r", "refresh", "sessions.refresh"));
        menu
    }

    fn run_command(&mut self, id: &str, _args: &[String], ctx: &mut Ctx) -> bool {
        let key = match id {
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
        row_tip(&self.lines().0, &self.cursor, row)
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        // A question being asked takes keys, not clicks.
        if self.confirm.is_some() {
            return Handled::No;
        }
        let rows = self.lines().1;
        match self.cursor.mouse(&ev, ctx.double_click(), &rows) {
            Some(ListMouse::Activate) => self.handle_key(enter(), ctx),
            Some(ListMouse::Moved) => Handled::Yes,
            None => Handled::No,
        }
    }

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        if let PaneEvent::Sessions(view) = ev {
            // The highlight stays on the same row when the list changes under it.
            let was = self.selected().map(|item| item.key());
            self.view = Arc::clone(view);
            self.content.changed();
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
                None => true,
            };
            if !still {
                self.confirm = None;
            }
        }
    }

    fn hints(&self) -> Vec<(String, String)> {
        if self.filtering {
            return [("Enter", "keep filter"), ("Esc", "clear")]
                .iter()
                .map(|(key, label)| (key.to_string(), label.to_string()))
                .collect();
        }
        let keys: &[(&str, &str)] = match (&self.confirm, self.selected()) {
            (Some(_), _) => &[("y", "end it"), ("other", "keep")],
            (None, Some(Item::Session(_))) => &[
                ("Enter", "show"),
                ("x", "end…"),
                ("i", "interrupt"),
                ("d", "detach others"),
                ("/", "filter"),
                ("r", "refresh"),
            ],
            (None, Some(Item::Attached(_))) => &[("R", "restart"), ("c", "copy"), ("/", "filter")],
            (None, Some(Item::Job(job))) if job.running => &[
                ("Enter", "output"),
                ("x", "end…"),
                ("i", "interrupt"),
                ("a", "run again"),
                ("n", "rename"),
                ("s", "sort"),
                ("/", "filter"),
                ("o", "all workspaces"),
            ],
            (None, Some(Item::Job(_))) => &[
                ("Enter", "output"),
                ("a", "run again"),
                ("f", "forget"),
                ("F", "forget finished"),
                ("n", "rename"),
                ("s", "sort"),
                ("/", "filter"),
            ],
            _ => &[
                ("Enter", "show"),
                ("x", "end…"),
                ("r", "refresh"),
                ("↑↓", "move"),
            ],
        };
        keys.iter()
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
    fn sessions_here_come_first_then_the_hosts() {
        let pane = pane();
        let (lines, at) = pane.lines();
        let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        assert_eq!(at.len(), 2);
        assert!(text[at[0]].contains("robotou-12345678-1"), "{text:#?}");
        assert!(text[at[0]].contains("○ detached"), "{text:#?}");
        assert!(text[at[1]].contains("● here "), "{text:#?}");
        assert!(text[at[1]].contains("  1m  bash"), "{text:#?}");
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
        assert!(text.iter().any(|l| l == "Jobs on the host"), "{text:?}");
        assert!(text.iter().any(|l| l == "Attached while connected"));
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
        pane.handle_key(key(KeyCode::Char('c')), &mut ctx);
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

        app.handle_key(KeyEvent::new(
            KeyCode::Char('a'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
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
    fn typing_after_a_slash_filters_every_group_and_esc_clears_it() {
        let mut pane = with_jobs();
        let mut ctx = Ctx::new();
        pane.handle_key(key(KeyCode::Char('/')), &mut ctx);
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
            .any(|l| l == "Jobs on the host · by output"));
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
        pane.handle_key(key(KeyCode::Char('n')), &mut ctx);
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
}

//! The history view: a tab in the main area with the commit graph on the left, and on the right
//! the chosen commit (hash, author, date, whole message) with the files it changed as a folder
//! tree. Enter on a file opens its diff in that commit. It shows every branch and tag, or only
//! HEAD's history (`a` switches). Git runs on a worker of its own, on the host for a remote
//! workspace (see [`crate::repo::host_for`]).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use robotou_core::marking::Marking;
use robotou_core::{t, Ctx, Handled, Pane, PaneKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::changes::{tree_rows, Row, RowKind, Section};
use crate::graph::{layout_graph, GraphRow};
use crate::repo::{Commit, CommitDetail};
use crate::view::{self, put, relative_time};
use crate::worker::{GitJob, GitResult, GitWorker};
use crate::ChangeKey;

/// Side by side from this width; above and below when narrower.
const SIDE_BY_SIDE: u16 = 100;

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    root: Option<String>,
    /// Only HEAD's history.
    #[serde(default)]
    head_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Loading {
    Waiting,
    Ready,
    Failed(String),
}

/// Where things were drawn, for the mouse.
#[derive(Debug, Default, Clone, Copy)]
struct Areas {
    log: Rect,
    files: Rect,
}

pub struct HistoryPane {
    root: PathBuf,
    worker: Option<GitWorker>,
    /// Every branch and tag, or HEAD's history only.
    all: bool,
    loading: Loading,
    commits: Vec<Commit>,
    graph: Vec<GraphRow>,
    sel: usize,
    top: usize,
    /// The commit shown on the right, once it has come.
    detail: Option<CommitDetail>,
    /// The commit asked for last; an answer for another one is stale.
    asked: Option<String>,
    collapsed: HashSet<String>,
    rows: Vec<Row>,
    file_sel: usize,
    file_top: usize,
    sticky: robotou_core::StickyRows,
    /// Keys go to the files rather than the log.
    in_files: bool,
    areas: Areas,
    /// A commit to choose once the history has come (`git history <commit>`).
    want: Option<String>,
}

impl HistoryPane {
    /// The history of the repository that contains `root`. Nothing runs until it is drawn.
    pub fn new(root: &Path) -> Self {
        HistoryPane {
            root: root.to_path_buf(),
            worker: None,
            all: true,
            loading: Loading::Waiting,
            commits: Vec::new(),
            graph: Vec::new(),
            sel: 0,
            top: 0,
            detail: None,
            asked: None,
            collapsed: HashSet::new(),
            rows: Vec::new(),
            file_sel: 0,
            file_top: 0,
            sticky: Default::default(),
            in_files: false,
            areas: Areas::default(),
            want: None,
        }
    }

    pub fn from_state(state: &Value) -> Self {
        let saved: Saved = serde_json::from_value(state.clone()).unwrap_or_default();
        let root = saved
            .root
            .filter(|r| !r.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let mut pane = HistoryPane::new(&root);
        pane.all = !saved.head_only;
        pane
    }

    fn send(&mut self, job: GitJob) {
        if self.worker.is_none() {
            let host = crate::repo::host_for(&self.root);
            self.worker = Some(GitWorker::spawn_with(self.root.clone(), host));
        }
        if let Some(worker) = &self.worker {
            worker.send(job);
        }
    }

    fn reload(&mut self) {
        self.loading = Loading::Waiting;
        self.send(GitJob::History { all: self.all });
    }

    /// Asks for the chosen commit, unless it is the one shown or asked for.
    fn ask_detail(&mut self) {
        let Some(commit) = self.commits.get(self.sel) else {
            return;
        };
        if self.asked.as_deref() == Some(commit.hash.as_str()) {
            return;
        }
        let job = GitJob::Detail {
            hash: commit.hash.clone(),
            parent: commit.parents.first().cloned(),
        };
        self.asked = Some(commit.hash.clone());
        self.send(job);
    }

    fn rebuild_rows(&mut self) {
        self.rows = match &self.detail {
            Some(detail) => tree_rows(&detail.files, Section::Changes, &self.collapsed),
            None => Vec::new(),
        };
        self.file_sel = self.file_sel.min(self.rows.len().saturating_sub(1));
    }

    fn take(&mut self, result: GitResult, ctx: &mut Ctx) -> bool {
        match result {
            GitResult::Repo(Err(why)) => self.loading = Loading::Failed(why),
            GitResult::Repo(Ok(_)) => return false,
            GitResult::History(Ok(commits)) => {
                // Keep the same commit chosen across a reload.
                let chosen = self
                    .want
                    .take()
                    .or_else(|| self.commits.get(self.sel).map(|c| c.hash.clone()));
                self.graph = layout_graph(&commits);
                self.commits = commits;
                self.sel = chosen
                    .and_then(|hash| self.commits.iter().position(|c| c.hash.starts_with(&hash)))
                    .unwrap_or(0);
                self.loading = Loading::Ready;
                self.asked = None;
                self.ask_detail();
            }
            GitResult::History(Err(why)) => self.loading = Loading::Failed(why),
            GitResult::Detail { hash, detail } => {
                if self.asked.as_deref() != Some(hash.as_str()) {
                    return false;
                }
                match detail {
                    Ok(detail) => {
                        self.detail = Some(detail);
                        self.file_sel = 0;
                        self.file_top = 0;
                        self.rebuild_rows();
                    }
                    Err(e) => ctx.notify(e),
                }
            }
            GitResult::CommitFileDiff { hash, path, text } => match text {
                Ok(text) if text.trim().is_empty() => {
                    ctx.notify(t!("no changes in {shown}", shown = path))
                }
                Ok(text) => {
                    let short: String = hash.chars().take(7).collect();
                    ctx.open_scratch(format!("{short}: {path}"), text, Some("diff"));
                }
                Err(e) => ctx.notify(e),
            },
            _ => return false,
        }
        true
    }

    fn choose(&mut self, index: usize) {
        if self.commits.is_empty() {
            return;
        }
        self.sel = index.min(self.commits.len() - 1);
        self.ask_detail();
    }

    fn choose_file(&mut self, index: usize) {
        if !self.rows.is_empty() {
            self.file_sel = index.min(self.rows.len() - 1);
        }
    }

    /// Enter on a file: its diff in the commit; on a folder: folds or unfolds it.
    fn open_file(&mut self) {
        let Some(row) = self.rows.get(self.file_sel).cloned() else {
            return;
        };
        match row.kind {
            RowKind::Folder { .. } => {
                if !self.collapsed.remove(&row.key) {
                    self.collapsed.insert(row.key);
                }
                self.rebuild_rows();
            }
            RowKind::File => {
                let Some(detail) = &self.detail else { return };
                let parent = self
                    .commits
                    .iter()
                    .find(|c| c.hash == detail.hash)
                    .and_then(|c| c.parents.first().cloned());
                let job = GitJob::CommitFileDiff {
                    hash: detail.hash.clone(),
                    parent,
                    path: row.path,
                };
                self.send(job);
            }
            RowKind::Header => {}
        }
    }

    fn set_fold(&mut self, fold: bool) {
        let Some(row) = self.rows.get(self.file_sel) else {
            return;
        };
        if let RowKind::Folder { collapsed } = row.kind {
            if collapsed != fold {
                self.open_file();
            }
        }
    }

    fn page(&self) -> usize {
        let area = if self.in_files {
            self.areas.files
        } else {
            self.areas.log
        };
        usize::from(area.height.max(2)) - 1
    }

    /// The lines above the files: hash, author, date, the message (wrapped at `width`) and how
    /// many files.
    fn detail_lines(&self, now: i64, width: usize) -> Vec<(String, Style)> {
        let Some(detail) = &self.detail else {
            return vec![(t!("loading…"), Style::default().fg(Color::DarkGray))];
        };
        let dim = Style::default().fg(Color::DarkGray);
        let mut lines = vec![
            (detail.hash.clone(), Style::default().fg(Color::Yellow)),
            (
                if detail.email.is_empty() {
                    detail.author.clone()
                } else {
                    format!("{} <{}>", detail.author, detail.email)
                },
                Style::default(),
            ),
            (
                format!(
                    "{} · {}",
                    utc_date(detail.time),
                    relative_time(detail.time, now)
                ),
                dim,
            ),
            (String::new(), Style::default()),
        ];
        for (i, line) in detail.message.lines().enumerate() {
            let style = if i == 0 {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            for part in wrap(line, width) {
                lines.push((part, style));
            }
        }
        lines.push((String::new(), Style::default()));
        lines.push((
            t!("{count} file(s) changed", count = detail.files.len()),
            dim,
        ));
        lines
    }
}

/// `2026-12-10 08:01 UTC` for seconds since the epoch.
pub fn utc_date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rest / 3_600,
        rest % 3_600 / 60
    )
}

/// `line` broken at spaces into pieces of at most `width` columns (a longer word stays whole and
/// is clipped where it is drawn).
fn wrap(line: &str, width: usize) -> Vec<String> {
    use robotou_core::cells::width as cols;
    let width = width.max(8);
    let mut out = Vec::new();
    let mut current = String::new();
    for word in line.split(' ') {
        let wanted = if current.is_empty() {
            cols(word)
        } else {
            cols(&current) + 1 + cols(word)
        };
        if wanted > width && !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    out.push(current);
    out
}

/// Moves `top` so that `sel` is on screen in `height` rows.
fn follow(top: &mut usize, sel: usize, height: usize) {
    let height = height.max(1);
    if sel < *top {
        *top = sel;
    } else if sel >= *top + height {
        *top = sel + 1 - height;
    }
}

fn inside(area: Rect, column: u16, row: u16) -> bool {
    column >= area.x && column < area.right() && row >= area.y && row < area.bottom()
}

impl Pane for HistoryPane {
    fn kind(&self) -> PaneKind {
        PaneKind::GitHistory
    }

    fn title(&self) -> String {
        t!("git history")
    }

    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        _focused: bool,
        _scrollbars: &mut Vec<robotou_core::scrollbar::ScrollbarRegion>,
    ) {
        if self.worker.is_none() {
            self.reload();
        }
        match &self.loading {
            Loading::Waiting if self.commits.is_empty() => {
                return view::message(area, buf, &t!("reading the history…"));
            }
            Loading::Failed(why) => return view::message(area, buf, why),
            _ => {}
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        // The heading: which history, and the keys.
        let scope = if self.all {
            t!("all branches")
        } else {
            t!("this branch")
        };
        let heading = t!(
            "{count} commits · {scope} (a switches) · Tab files · Enter diff",
            count = self.commits.len(),
            scope
        );
        put(
            buf,
            area.x + 1,
            area.y,
            area.right(),
            &heading,
            Style::default().fg(Color::DarkGray),
        );
        let body = Rect {
            y: area.y + 1,
            height: area.height.saturating_sub(1),
            ..area
        };
        let (log, side) = if body.width >= SIDE_BY_SIDE {
            let left = body.width * 11 / 20;
            (
                Rect {
                    width: left,
                    ..body
                },
                Rect {
                    x: body.x + left + 1,
                    width: body.width - left - 1,
                    ..body
                },
            )
        } else {
            let top = body.height / 2;
            (
                Rect {
                    height: top,
                    ..body
                },
                Rect {
                    y: body.y + top + 1,
                    height: body.height.saturating_sub(top + 1),
                    ..body
                },
            )
        };
        // The line between the two.
        let line = Style::default().fg(Color::DarkGray);
        if body.width >= SIDE_BY_SIDE {
            for y in body.y..body.bottom() {
                buf[(side.x - 1, y)].set_symbol("│").set_style(line);
            }
        } else if side.y > body.y {
            for x in body.x..body.right() {
                buf[(x, side.y - 1)].set_symbol("─").set_style(line);
            }
        }
        follow(&mut self.top, self.sel, usize::from(log.height));
        view::draw_log(
            log,
            buf,
            &self.commits,
            &self.graph,
            if self.in_files { usize::MAX } else { self.sel },
            self.top,
            now,
        );
        // Keep the chosen commit marked while the files have the keys.
        if self.in_files && self.sel >= self.top {
            let y = log.y + (self.sel - self.top) as u16;
            if y < log.bottom() {
                buf.set_style(
                    Rect {
                        y,
                        height: 1,
                        ..log
                    },
                    Style::default().bg(Color::DarkGray),
                );
            }
        }
        // The commit, then its files.
        let lines = self.detail_lines(now, usize::from(side.width.saturating_sub(2)));
        let shown = lines.len().min(usize::from(side.height / 2).max(4));
        for (i, (text, style)) in lines.iter().take(shown).enumerate() {
            put(
                buf,
                side.x + 1,
                side.y + i as u16,
                side.right(),
                text,
                *style,
            );
        }
        let files = Rect {
            y: side.y + shown as u16,
            height: side.height.saturating_sub(shown as u16),
            ..side
        };
        self.areas = Areas { log, files };
        self.sticky = robotou_core::StickyRows::follow(
            &mut self.file_top,
            files.height.into(),
            self.rows.len(),
            self.file_sel,
            |i| self.rows[i].depth,
        );
        let sel = if self.in_files {
            self.file_sel
        } else {
            usize::MAX
        };
        view::draw_changes(
            files,
            buf,
            &self.rows,
            &Marking::<ChangeKey>::default(),
            sel,
            self.file_top,
            self.sticky,
        );
    }

    fn handle_key(&mut self, key: KeyEvent, _ctx: &mut Ctx) -> Handled {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Handled::No;
        }
        let page = self.page();
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.in_files = !self.in_files && !self.rows.is_empty()
            }
            KeyCode::Esc if self.in_files => self.in_files = false,
            KeyCode::Char('a') => {
                self.all = !self.all;
                self.reload();
            }
            KeyCode::F(5) => self.reload(),
            _ if self.in_files => match key.code {
                KeyCode::Up => self.choose_file(self.file_sel.saturating_sub(1)),
                KeyCode::Down => self.choose_file(self.file_sel + 1),
                KeyCode::PageUp => self.choose_file(self.file_sel.saturating_sub(page)),
                KeyCode::PageDown => self.choose_file(self.file_sel + page),
                KeyCode::Home => self.choose_file(0),
                KeyCode::End => self.choose_file(usize::MAX),
                KeyCode::Left => self.set_fold(true),
                KeyCode::Right => self.set_fold(false),
                KeyCode::Enter => self.open_file(),
                _ => return Handled::No,
            },
            KeyCode::Up => self.choose(self.sel.saturating_sub(1)),
            KeyCode::Down => self.choose(self.sel + 1),
            KeyCode::PageUp => self.choose(self.sel.saturating_sub(page)),
            KeyCode::PageDown => self.choose(self.sel + page),
            KeyCode::Home => self.choose(0),
            KeyCode::End => self.choose(usize::MAX),
            KeyCode::Enter => {
                self.in_files = !self.rows.is_empty();
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn tooltip(&self, column: u16, row: u16) -> Option<Vec<String>> {
        if inside(self.areas.files, column, row) {
            return self.sticky.hint((row - self.areas.files.y).into());
        }
        None
    }

    fn handle_mouse(&mut self, ev: MouseEvent, _ctx: &mut Ctx) -> Handled {
        let (column, row) = (ev.column, ev.row);
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if inside(self.areas.log, column, row) {
                    self.in_files = false;
                    self.choose(self.top + usize::from(row - self.areas.log.y));
                } else if inside(self.areas.files, column, row) {
                    let slot = usize::from(row - self.areas.files.y);
                    let index = self.sticky.source(self.file_top, slot);
                    if index < self.rows.len() {
                        // A click on the chosen file opens it.
                        let again = self.in_files && index == self.file_sel;
                        self.in_files = true;
                        self.choose_file(index);
                        if !self.sticky.pinned(slot)
                            && (again || matches!(self.rows[index].kind, RowKind::Folder { .. }))
                        {
                            self.open_file();
                        }
                    }
                } else {
                    return Handled::No;
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let down = ev.kind == MouseEventKind::ScrollDown;
                if inside(self.areas.files, column, row) {
                    self.file_top = robotou_core::StickyRows::scroll(
                        self.file_top
                            .saturating_add_signed(if down { 3 } else { -3 }),
                        self.areas.files.height.into(),
                        self.rows.len(),
                        &mut self.file_sel,
                        |i| self.rows[i].depth,
                    );
                } else {
                    let next = if down {
                        self.sel + 3
                    } else {
                        self.sel.saturating_sub(3)
                    };
                    self.choose(next);
                }
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn hints(&self) -> Vec<(String, String)> {
        let mut hints = vec![
            ("Tab".to_string(), t!("commit / files")),
            ("Enter".to_string(), t!("diff")),
            ("a".to_string(), t!("all branches / this one")),
            ("F5".to_string(), t!("reload")),
        ];
        if self.in_files {
            hints.push(("←/→".to_string(), t!("fold")));
        }
        hints
    }

    fn wants_esc(&self) -> bool {
        self.in_files
    }

    fn save_state(&self) -> Value {
        serde_json::to_value(Saved {
            root: Some(self.root.to_string_lossy().into_owned()),
            head_only: !self.all,
        })
        .unwrap_or(Value::Null)
    }

    fn tick_ctx(&mut self, ctx: &mut Ctx) -> bool {
        let results = match &self.worker {
            Some(worker) => worker.drain(),
            None => return false,
        };
        let mut changed = false;
        for result in results {
            changed |= self.take(result, ctx);
        }
        changed
    }

    /// `git history [commit]`: reads the history again, choosing `commit` when given.
    fn run_command(&mut self, id: &str, args: &[String], _ctx: &mut Ctx) -> bool {
        if id != "git.history" {
            return false;
        }
        if let Some(hash) = args.first() {
            self.want = Some(hash.clone());
            self.in_files = false;
        }
        self.reload();
        true
    }

    fn status(&self) -> Option<String> {
        self.commits
            .get(self.sel)
            .map(|c| c.hash.chars().take(7).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_line_wraps_at_spaces() {
        assert_eq!(
            wrap("one two three four", 9),
            vec!["one two", "three", "four"]
        );
        assert_eq!(wrap("", 9), vec![""]);
    }

    #[test]
    fn dates_are_told_in_utc() {
        assert_eq!(utc_date(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_date(1_796_896_860), "2026-12-10 10:01 UTC");
        assert_eq!(utc_date(951_782_400), "2000-02-29 00:00 UTC");
    }
}

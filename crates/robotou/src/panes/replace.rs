//! The Replace in files pane: files and changed lines can be ticked before one apply writes them.

use std::collections::HashMap;
use std::path::PathBuf;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_core::{Ctx, Handled, MenuItem, Pane, PaneEvent, PaneKind};

use super::list::{
    enter, menu_item, render_tree_rows, row_tip, set_first, ListCursor, ListMouse, OPEN,
};

const TOGGLE: &str = "replace.toggle";
const APPLY: &str = "replace.apply";
const APPLY_PROJECT: &str = "project.replace_apply";
const PREVIEW_CHARS: usize = 24;
const PREVIEW_BEFORE: usize = 8;

fn line_preview(text: &str, changed_at: u32) -> String {
    let count = text.chars().count();
    if count <= PREVIEW_CHARS + 2 {
        return text.to_string();
    }
    let changed_at = (changed_at as usize).min(count);
    let start = changed_at.saturating_sub(PREVIEW_BEFORE);
    let body: String = text.chars().skip(start).take(PREVIEW_CHARS).collect();
    let end = start + body.chars().count();
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        body,
        if end < count { "…" } else { "" }
    )
}

/// One changed source line shown in the preview.
#[derive(Debug, Clone)]
pub struct ReplaceLineView {
    pub line: u32,
    pub col: u32,
    pub old: String,
    pub new: String,
}

impl ReplaceLineView {
    pub(crate) fn new(line: u32, col: u32, old: &str, new: &str) -> Self {
        Self {
            line,
            col,
            old: line_preview(old, col),
            new: line_preview(new, col),
        }
    }
}

/// One file shown in the preview.
#[derive(Debug, Clone)]
pub struct ReplaceFileView {
    pub path: PathBuf,
    pub name: String,
    pub lines: Vec<ReplaceLineView>,
    pub issue: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    File(usize),
    Line(usize, usize),
}

struct File {
    view: ReplaceFileView,
    checked: Vec<bool>,
    result: Option<String>,
}

/// A replacement preview. Its file contents and versions stay in the app, not in this pane.
pub struct ReplacePane {
    files: Vec<File>,
    notices: Vec<String>,
    summary: Option<String>,
    cursor: ListCursor,
    applying: bool,
    applied: bool,
    content: robotou_core::scrollbar::ScrollContent,
}

impl ReplacePane {
    pub fn new(files: Vec<ReplaceFileView>, notices: Vec<String>) -> Self {
        let files = files
            .into_iter()
            .map(|mut view| {
                for line in &mut view.lines {
                    line.old = line_preview(&line.old, line.col);
                    line.new = line_preview(&line.new, line.col);
                }
                File {
                    checked: vec![true; view.lines.len()],
                    view,
                    result: None,
                }
            })
            .collect();
        Self {
            files,
            notices,
            summary: None,
            cursor: ListCursor::default(),
            applying: false,
            applied: false,
            content: robotou_core::scrollbar::ScrollContent::new(),
        }
    }

    /// A restored session keeps no actionable preview.
    pub fn expired() -> Self {
        Self {
            files: Vec::new(),
            notices: vec![t!("This replace preview has expired.")],
            summary: None,
            cursor: ListCursor::default(),
            applying: false,
            applied: true,
            content: robotou_core::scrollbar::ScrollContent::new(),
        }
    }

    fn selected_counts(&self) -> (usize, usize) {
        let mut lines = 0;
        let mut files = 0;
        for file in &self.files {
            let count = file.checked.iter().filter(|checked| **checked).count();
            lines += count;
            files += usize::from(count > 0);
        }
        (lines, files)
    }

    fn checkbox(file: &File) -> &'static str {
        let checked = file.checked.iter().filter(|checked| **checked).count();
        match (checked, file.checked.len()) {
            (0, _) => "[ ]",
            (n, total) if n == total => "[x]",
            _ => "[-]",
        }
    }

    fn one_row(text: &str) -> String {
        text.replace('\t', "⇥")
            .replace('\r', "␍")
            .replace('\n', "↵")
    }

    fn rows(&self) -> (Vec<Line<'static>>, Vec<Item>, Vec<usize>) {
        let mut rows = Vec::new();
        for notice in self.summary.iter().chain(&self.notices) {
            rows.push(Line::styled(
                notice.clone(),
                Style::default().fg(Color::Yellow),
            ));
        }
        if !rows.is_empty() && !self.files.is_empty() {
            rows.push(Line::raw(String::new()));
        }

        let mut items = Vec::new();
        let mut item_rows = Vec::new();
        for (file_index, file) in self.files.iter().enumerate() {
            item_rows.push(rows.len());
            items.push(Item::File(file_index));
            let mut heading = format!(
                "{} {} ({})",
                Self::checkbox(file),
                file.view.name,
                file.view.lines.len()
            );
            if let Some(issue) = &file.view.issue {
                heading.push_str(" — ");
                heading.push_str(issue);
            }
            if let Some(result) = &file.result {
                heading.push_str(" — ");
                heading.push_str(result);
            }
            rows.push(Line::styled(
                heading,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));

            for (line_index, line) in file.view.lines.iter().enumerate() {
                item_rows.push(rows.len());
                items.push(Item::Line(file_index, line_index));
                let tick = if file.checked[line_index] {
                    "[x]"
                } else {
                    "[ ]"
                };
                rows.push(Line::from(vec![
                    Span::raw(format!("  {tick} {:>5}  - ", line.line + 1)),
                    Span::styled(Self::one_row(&line.old), Style::default().fg(Color::Red)),
                    Span::raw("  →  + "),
                    Span::styled(Self::one_row(&line.new), Style::default().fg(Color::Green)),
                ]));
            }
        }
        (rows, items, item_rows)
    }

    fn selected_item(&self) -> Option<Item> {
        let (_, items, _) = self.rows();
        items.get(self.cursor.selected).copied()
    }

    fn toggle_selected(&mut self) {
        if self.applying || self.applied {
            return;
        }
        match self.selected_item() {
            Some(Item::File(index)) => {
                if let Some(file) = self.files.get_mut(index) {
                    let on = !file.checked.iter().all(|checked| *checked);
                    file.checked.fill(on);
                }
            }
            Some(Item::Line(file, line)) => {
                if let Some(checked) = self
                    .files
                    .get_mut(file)
                    .and_then(|file| file.checked.get_mut(line))
                {
                    *checked = !*checked;
                }
            }
            None => {}
        }
    }

    fn open_selected(&self, ctx: &mut Ctx) {
        let Some(item) = self.selected_item() else {
            return;
        };
        let (file, line, col) = match item {
            Item::File(file) => {
                let Some(file) = self.files.get(file) else {
                    return;
                };
                let (line, col) = file
                    .view
                    .lines
                    .first()
                    .map_or((0, 0), |line| (line.line, line.col));
                (&file.view, line, col)
            }
            Item::Line(file, line) => {
                let Some(file) = self.files.get(file) else {
                    return;
                };
                let Some(line) = file.view.lines.get(line) else {
                    return;
                };
                (&file.view, line.line, line.col)
            }
        };
        ctx.open_at(file.path.clone(), line, col);
    }

    fn apply(&mut self, ctx: &mut Ctx) {
        if self.applying || self.applied {
            return;
        }
        let selected: Vec<String> = self
            .files
            .iter()
            .enumerate()
            .flat_map(|(file, item)| {
                item.checked
                    .iter()
                    .enumerate()
                    .filter(|(_, checked)| **checked)
                    .map(move |(line, _)| format!("{file}:{line}"))
            })
            .collect();
        if selected.is_empty() {
            ctx.notify(t!("no lines are ticked"));
            return;
        }
        self.applying = true;
        ctx.run(APPLY_PROJECT, selected);
    }
}

impl Pane for ReplacePane {
    fn kind(&self) -> PaneKind {
        PaneKind::Replace
    }

    fn title(&self) -> String {
        let (lines, files) = self.selected_counts();
        t!("Replace: {lines} lines in {files} files", lines, files)
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if part != robotou_core::ScrollbarPart::Replace {
            return;
        }
        let rows = self.rows().2;
        set_first(&mut self.cursor, first, &rows);
    }

    fn render(
        &mut self,
        area: Rect,
        screen: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        let (rows, items, item_rows) = self.rows();
        if rows.is_empty() {
            Paragraph::new(tr("Nothing here.")).render(area, screen);
            return;
        }
        self.cursor.clamp(items.len());
        let first = item_rows.first().copied().unwrap_or(rows.len());
        let total = rows.len();
        let position =
            robotou_core::ScrollPosition::new(total, area.height as usize, self.cursor.top);
        let content = robotou_core::scrollbar::content_area(area, position.total > position.shown);
        render_tree_rows(content, screen, rows, &item_rows, &mut self.cursor, |i| {
            usize::from(matches!(
                i.checked_sub(first).and_then(|j| items.get(j)),
                Some(Item::Line(..))
            ))
        });
        if let Some(region) = robotou_core::scrollbar::draw(
            area,
            robotou_core::ScrollPosition::new(total, area.height as usize, self.cursor.top),
            robotou_core::ScrollbarPart::Replace,
            self.content.get(),
            focused,
            screen,
        ) {
            scrollbars.push(region);
        }
    }

    fn context_menu(&self) -> Vec<MenuItem> {
        vec![
            menu_item("o", "open", OPEN),
            menu_item("t", "tick or untick", TOGGLE),
            menu_item("a", "apply replacements", APPLY),
        ]
    }

    fn run_command(&mut self, id: &str, _args: &[String], ctx: &mut Ctx) -> bool {
        match id {
            OPEN => self.open_selected(ctx),
            TOGGLE => self.toggle_selected(),
            APPLY => self.apply(ctx),
            _ => return false,
        }
        true
    }

    fn tooltip(&self, _column: u16, row: u16) -> Option<Vec<String>> {
        row_tip(&self.rows().0, &self.cursor, row)
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        let (_, items, _) = self.rows();
        if self.cursor.handle_key(&key, items.len()) {
            return Handled::Yes;
        }
        match key.code {
            KeyCode::Char(' ') => self.toggle_selected(),
            KeyCode::Enter => self.open_selected(ctx),
            KeyCode::Char('a') if key.modifiers.is_empty() => self.apply(ctx),
            KeyCode::Esc if self.applying => ctx.notify(t!("replacements are still being applied")),
            KeyCode::Esc => ctx.run("pane.close", Vec::new()),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        let (_, _, item_rows) = self.rows();
        match self.cursor.mouse(&ev, ctx.double_click(), &item_rows) {
            Some(ListMouse::Activate) => self.handle_key(enter(), ctx),
            Some(ListMouse::Moved) => Handled::Yes,
            None => Handled::No,
        }
    }

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        self.content.changed();
        match ev {
            PaneEvent::ReplaceApplying => {
                self.applying = true;
                self.summary = Some(t!("applying replacements…"));
            }
            PaneEvent::ReplaceResults { summary, files } => {
                let results: HashMap<usize, &String> = files
                    .iter()
                    .map(|(index, result)| (*index, result))
                    .collect();
                for (index, file) in self.files.iter_mut().enumerate() {
                    file.result = results.get(&index).map(|result| (*result).clone());
                }
                self.summary = Some(summary.clone());
                self.applying = false;
                self.applied = true;
            }
            _ => {}
        }
    }

    fn hints(&self) -> Vec<(String, String)> {
        [
            ("Space", "toggle"),
            ("Enter", "open"),
            ("a", "apply"),
            ("↑↓", "move"),
        ]
        .into_iter()
        .map(|(key, label)| (key.to_string(), label.to_string()))
        .collect()
    }

    fn wants_esc(&self) -> bool {
        true
    }

    fn esc_hint(&self) -> String {
        "close preview".into()
    }

    fn status(&self) -> Option<String> {
        self.summary
            .clone()
            .or_else(|| self.notices.first().cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn a_long_line_shows_the_changed_part_with_bounded_context() {
        let prefix = "x".repeat(600);
        let mut pane = ReplacePane::new(
            vec![ReplaceFileView {
                path: "a.txt".into(),
                name: "a.txt".into(),
                lines: vec![ReplaceLineView {
                    line: 0,
                    col: 600,
                    old: format!("{prefix}needle"),
                    new: format!("{prefix}pin"),
                }],
                issue: None,
            }],
            Vec::new(),
        );
        let line = &pane.files[0].view.lines[0];
        assert!(line.old.chars().count() <= PREVIEW_CHARS + 2);
        assert!(line.new.chars().count() <= PREVIEW_CHARS + 2);

        let area = Rect::new(0, 0, 80, 10);
        let mut screen = Buffer::empty(area);
        pane.render(area, &mut screen, true, &mut Vec::new());
        let shown: String = screen.content.iter().map(|cell| cell.symbol()).collect();
        let tooltip = pane.tooltip(1, 1).unwrap_or_default().join("\n");
        assert!(shown.contains("needle") || tooltip.contains("needle"));
        assert!(shown.contains("pin") || tooltip.contains("pin"));
    }

    fn pane() -> ReplacePane {
        ReplacePane::new(
            vec![ReplaceFileView {
                path: "/p/a.rs".into(),
                name: "a.rs".into(),
                lines: vec![
                    ReplaceLineView {
                        line: 1,
                        col: 2,
                        old: "old one".into(),
                        new: "new one".into(),
                    },
                    ReplaceLineView {
                        line: 3,
                        col: 0,
                        old: "old two".into(),
                        new: "new two".into(),
                    },
                ],
                issue: None,
            }],
            vec!["warning".into()],
        )
    }

    #[test]
    fn a_line_and_a_file_can_be_ticked_and_apply_sends_only_ticked_lines() {
        let mut pane = pane();
        assert_eq!(pane.title(), "Replace: 2 lines in 1 files");
        pane.handle_key(key(KeyCode::Down), &mut Ctx::new());
        pane.handle_key(key(KeyCode::Char(' ')), &mut Ctx::new());
        assert_eq!(pane.title(), "Replace: 1 lines in 1 files");
        let mut ctx = Ctx::new();
        pane.handle_key(key(KeyCode::Char('a')), &mut ctx);
        assert_eq!(
            ctx.take_requests(),
            [robotou_core::Request::Run {
                command: APPLY_PROJECT.into(),
                args: vec!["0:1".into()],
            }]
        );
        pane.handle_key(key(KeyCode::Char('a')), &mut ctx);
        assert!(ctx.is_empty(), "a held key does not apply twice");
    }

    #[test]
    fn a_restored_preview_is_expired_and_cannot_apply() {
        let mut pane = ReplacePane::expired();
        let mut ctx = Ctx::new();
        pane.handle_key(key(KeyCode::Char('a')), &mut ctx);
        assert!(ctx.is_empty());
        assert!(pane.status().unwrap().contains("expired"));
    }

    #[test]
    fn enter_opens_the_line_and_the_mouse_selects_items() {
        let mut pane = pane();
        let mut ctx = Ctx::new();
        pane.handle_key(key(KeyCode::Down), &mut ctx);
        pane.handle_key(key(KeyCode::Enter), &mut ctx);
        assert_eq!(
            ctx.take_requests(),
            [robotou_core::Request::OpenAt {
                path: PathBuf::from("/p/a.rs"),
                line: 1,
                col: 2,
            }]
        );

        let area = Rect::new(0, 0, 50, 8);
        pane.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
        let right = super::super::list::mouse_at(MouseEventKind::Down(MouseButton::Right), 4);
        assert_eq!(pane.handle_mouse(right, &mut ctx), Handled::Yes);
        assert_eq!(pane.selected_item(), Some(Item::Line(0, 1)));
    }
}

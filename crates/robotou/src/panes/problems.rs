//! The Problems pane: the diagnostics of every file, grouped by file. Up and Down select a
//! problem, Enter opens its file at its position. It is fed by the diagnostics the app routes to
//! it as `PaneEvent::Lsp`, so it is up to date while it is open.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_core::{Ctx, Diagnostic, Handled, LspReply, Pane, PaneEvent, PaneKind, Severity};

use super::list::{enter, menu_item, render_rows, row_tip, set_first, ListCursor, ListMouse, OPEN};

/// Diagnostics of every file, by path.
#[derive(Default)]
pub struct ProblemsPane {
    root: Option<PathBuf>,
    files: BTreeMap<PathBuf, Vec<Diagnostic>>,
    cursor: ListCursor,
    content: robotou_core::scrollbar::ScrollContent,
}

/// One row of the list: a file heading or a problem.
enum Row<'a> {
    File(&'a Path),
    Problem(&'a Diagnostic),
}

impl ProblemsPane {
    /// A pane that shows paths relative to the `root` in `state`.
    pub fn from_state(state: &serde_json::Value) -> Self {
        ProblemsPane {
            root: super::list::root_from_state(state),
            ..Self::default()
        }
    }

    /// Every problem in file order, as `(file, diagnostic)`.
    fn problems(&self) -> Vec<(&Path, &Diagnostic)> {
        self.files
            .iter()
            .flat_map(|(path, items)| items.iter().map(move |d| (path.as_path(), d)))
            .collect()
    }

    /// The rows drawn, and the row of the selected problem.
    fn rows(&self) -> (Vec<Row<'_>>, usize) {
        let mut rows = Vec::new();
        let mut selected_row = 0;
        let mut index = 0;
        for (path, items) in &self.files {
            if items.is_empty() {
                continue;
            }
            rows.push(Row::File(path.as_path()));
            for diag in items {
                if index == self.cursor.selected {
                    selected_row = rows.len();
                }
                rows.push(Row::Problem(diag));
                index += 1;
            }
        }
        (rows, selected_row)
    }

    /// Error and warning counts over every file.
    fn counts(&self) -> (usize, usize) {
        self.files
            .values()
            .flatten()
            .fold((0, 0), |(errors, warnings), d| match d.severity {
                Severity::Error => (errors + 1, warnings),
                Severity::Warning => (errors, warnings + 1),
                _ => (errors, warnings),
            })
    }

    /// The drawn lines of `rows`: a file heading, or a problem's place, severity and message.
    fn lines(&self, rows: Vec<Row<'_>>) -> Vec<Line<'static>> {
        rows.into_iter()
            .map(|row| match row {
                Row::File(path) => Line::styled(
                    super::list::display_path(path, self.root.as_deref()),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Row::Problem(diag) => {
                    let (word, color) = severity_word(diag.severity);
                    let head = format!(
                        "  {}:{} ",
                        diag.range.start.line + 1,
                        diag.range.start.col + 1
                    );
                    let tail = match &diag.source {
                        Some(source) => format!(" {} [{source}]", diag.message),
                        None => format!(" {}", diag.message),
                    };
                    Line::from(vec![
                        Span::raw(head),
                        Span::styled(word, Style::default().fg(color)),
                        Span::raw(tail),
                    ])
                }
            })
            .collect()
    }

    /// Stores the diagnostics of one file; an empty list removes the file.
    fn set_file(&mut self, path: &Path, items: &[Diagnostic]) {
        if items.is_empty() {
            self.files.remove(path);
        } else {
            self.files.insert(path.to_path_buf(), items.to_vec());
        }
        let count = self.problems().len();
        self.cursor.clamp(count);
        self.content.changed();
    }
}

fn severity_word(severity: Severity) -> (&'static str, Color) {
    match severity {
        Severity::Error => (tr("error"), Color::Red),
        Severity::Warning => (tr("warning"), Color::Yellow),
        Severity::Information => (tr("info"), Color::Blue),
        Severity::Hint => (tr("hint"), Color::Blue),
    }
}

impl Pane for ProblemsPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Problems
    }

    fn save_state(&self) -> serde_json::Value {
        serde_json::json!({ "root": self.root.as_ref().map(|r| r.to_string_lossy().into_owned()) })
    }

    fn title(&self) -> String {
        let (errors, warnings) = self.counts();
        let errors = if errors == 1 {
            t!("1 error")
        } else {
            t!("{n} errors", n = errors)
        };
        let warnings = if warnings == 1 {
            t!("1 warning")
        } else {
            t!("{n} warnings", n = warnings)
        };
        t!("Problems ({errors}, {warnings})", errors, warnings)
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if part != robotou_core::ScrollbarPart::Problems {
            return;
        }
        let item_rows: Vec<usize> = self
            .rows()
            .0
            .iter()
            .enumerate()
            .filter_map(|(i, row)| matches!(row, Row::Problem(_)).then_some(i))
            .collect();
        set_first(&mut self.cursor, first, &item_rows);
    }

    fn render(
        &mut self,
        area: Rect,
        screen: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        if self.files.is_empty() {
            Paragraph::new(tr("No problems.")).render(area, screen);
            return;
        }
        let (rows, selected_row) = self.rows();
        let total = rows.len();
        let lines = self.lines(rows);
        let position =
            robotou_core::ScrollPosition::new(total, area.height as usize, self.cursor.top);
        let content = robotou_core::scrollbar::content_area(area, position.total > position.shown);
        render_rows(content, screen, lines, selected_row, &mut self.cursor);
        if let Some(region) = robotou_core::scrollbar::draw(
            area,
            robotou_core::ScrollPosition::new(total, area.height as usize, self.cursor.top),
            robotou_core::ScrollbarPart::Problems,
            self.content.get(),
            focused,
            screen,
        ) {
            scrollbars.push(region);
        }
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        let count = self.problems().len();
        if self.cursor.handle_key(&key, count) {
            return Handled::Yes;
        }
        if key.code == KeyCode::Enter {
            let problems = self.problems();
            if let Some((path, diag)) = problems.get(self.cursor.selected) {
                ctx.run(
                    "lsp.jump",
                    vec![
                        path.to_string_lossy().into_owned(),
                        diag.range.start.line.to_string(),
                        diag.range.start.col.to_string(),
                    ],
                );
            }
            return Handled::Yes;
        }
        Handled::No
    }

    fn context_menu(&self) -> Vec<robotou_core::MenuItem> {
        vec![menu_item("o", "open", OPEN)]
    }

    fn run_command(&mut self, id: &str, _args: &[String], ctx: &mut Ctx) -> bool {
        if id == OPEN {
            self.handle_key(enter(), ctx);
            return true;
        }
        false
    }

    fn tooltip(&self, _column: u16, row: u16) -> Option<Vec<String>> {
        if self.files.is_empty() {
            return None;
        }
        row_tip(&self.lines(self.rows().0), &self.cursor, row)
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        // The rows of the problems, past the file headers.
        let rows = self
            .rows()
            .0
            .iter()
            .enumerate()
            .filter(|(_, row)| matches!(row, Row::Problem(_)))
            .map(|(at, _)| at)
            .collect::<Vec<_>>();
        match self.cursor.mouse(&ev, ctx.double_click(), &rows) {
            Some(ListMouse::Activate) => self.handle_key(enter(), ctx),
            Some(ListMouse::Moved) => Handled::Yes,
            None => Handled::No,
        }
    }

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        if let PaneEvent::Lsp(reply) = ev {
            if let LspReply::Diagnostics { path, items, .. } = reply.as_ref() {
                self.set_file(path, items);
            }
        }
    }

    fn hints(&self) -> Vec<(String, String)> {
        [("Enter", "open"), ("↑↓", "move")]
            .into_iter()
            .map(|(key, label)| (key.to_string(), label.to_string()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panes::list::{click_at, mouse_at};
    use ratatui::crossterm::event::MouseEventKind;

    fn runs(ctx: &mut Ctx) -> Vec<(String, Vec<String>)> {
        ctx.take_requests()
            .into_iter()
            .filter_map(|r| match r {
                robotou_core::Request::Run { command, args } => Some((command.to_string(), args)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn clicks_skip_file_headers_and_a_double_click_jumps() {
        let mut pane = ProblemsPane::from_state(&serde_json::Value::Null);
        let diag = |line| Diagnostic {
            range: robotou_core::LspRange {
                start: robotou_core::LspPos { line, col: 2 },
                end: robotou_core::LspPos { line, col: 3 },
            },
            severity: Severity::Error,
            message: "bad".into(),
            source: None,
            code: None,
        };
        pane.set_file(Path::new("/p/a.rs"), &[diag(1), diag(2)]);
        pane.set_file(Path::new("/p/b.rs"), &[diag(7)]);
        // Rows: a.rs, its two problems, b.rs, its problem.
        let mut ctx = Ctx::new();
        assert_eq!(
            pane.handle_mouse(click_at(3), &mut ctx),
            Handled::No,
            "a header"
        );
        pane.handle_mouse(click_at(4), &mut ctx);
        assert_eq!(pane.cursor.selected, 2);
        ctx.set_double_click(true);
        pane.handle_mouse(click_at(2), &mut ctx);
        assert_eq!(pane.cursor.selected, 1);
        assert_eq!(
            runs(&mut ctx),
            [(
                "lsp.jump".into(),
                vec!["/p/a.rs".into(), "2".into(), "2".into()]
            )]
        );
        ctx.set_double_click(false);
        pane.handle_mouse(mouse_at(MouseEventKind::ScrollUp, 0), &mut ctx);
        assert_eq!(pane.cursor.selected, 0);
    }
}

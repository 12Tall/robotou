//! The Problems pane: the diagnostics of every file, grouped by file. Up and Down select a
//! problem, Enter opens its file at its position. It is fed by the diagnostics the app routes to
//! it as `PaneEvent::Lsp`, so it is up to date while it is open.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_core::{Ctx, Diagnostic, Handled, LspReply, Pane, PaneEvent, PaneKind, Severity};

use super::list::{render_rows, ListCursor};

/// Diagnostics of every file, by path.
#[derive(Default)]
pub struct ProblemsPane {
    root: Option<PathBuf>,
    files: BTreeMap<PathBuf, Vec<Diagnostic>>,
    cursor: ListCursor,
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

    /// Stores the diagnostics of one file; an empty list removes the file.
    fn set_file(&mut self, path: &Path, items: &[Diagnostic]) {
        if items.is_empty() {
            self.files.remove(path);
        } else {
            self.files.insert(path.to_path_buf(), items.to_vec());
        }
        let count = self.problems().len();
        self.cursor.clamp(count);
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

    fn render(&mut self, area: Rect, screen: &mut Buffer, _focused: bool) {
        if self.files.is_empty() {
            Paragraph::new(tr("No problems.")).render(area, screen);
            return;
        }
        let (rows, selected_row) = self.rows();
        let lines: Vec<Line<'static>> = rows
            .into_iter()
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
            .collect();
        render_rows(area, screen, lines, selected_row, &mut self.cursor);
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

//! A query console: one sub-tab with its own editor, its result tabs and its prompt. Its
//! statements are split and coloured again only when the text changes.

use std::time::Instant;

use robotou_editor::buffer::Buffer;

use super::complete::Completion;
use super::dataview::DataView;
use super::grid::Grid;
use super::highlight::{self, Span};
use super::structure::DocLine;
use crate::sqlsplit::{self, Stmt};

/// What a run will send, kept while a confirmation is asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// The statement under the cursor.
    Statement(String),
    /// Every statement of the editor.
    Batch(String),
}

/// A question the console asks before it runs something risky. Only `yes` runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub work: Work,
    pub message: String,
    pub typed: String,
}

/// One line of a message result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    pub error: bool,
}

/// A text document: the structure view of a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doc {
    /// The lines.
    pub lines: Vec<DocLine>,
    /// First line shown.
    pub top: usize,
}

/// What a result tab shows.
#[derive(Debug)]
pub enum Body {
    /// A result set.
    Grid(Box<Grid>),
    /// Messages: rows affected, errors, the batch summary.
    Lines(Vec<Line>),
    /// A document that scrolls (structure view).
    Doc(Doc),
}

/// One result tab of a console.
#[derive(Debug)]
pub struct ResultTab {
    /// Unique within the pane; pages of a grid find their tab by it.
    pub id: u64,
    /// `#1`, `#2`, `summary`, `result`, `error`.
    pub title: String,
    pub body: Body,
}

/// Statements and colours of the text, valid for one edit version.
#[derive(Debug, Default)]
pub struct Analysis {
    version: Option<u64>,
    pub stmts: Vec<Stmt>,
    pub spans: Vec<Span>,
}

/// One query console.
pub struct Console {
    /// Unique within the pane.
    pub id: u64,
    /// Name of the connection it runs on; empty when none is chosen.
    pub conn: String,
    /// The query text and its cursor.
    pub editor: Buffer,
    /// Result tabs, in order.
    pub results: Vec<ResultTab>,
    /// Index of the shown result tab.
    pub active: usize,
    /// Job of the statement that is running, if any.
    pub busy: Option<u64>,
    /// When the running job was sent.
    pub started: Option<Instant>,
    /// Waiting for a confirmation.
    pub prompt: Option<Prompt>,
    /// The last message of the console, shown above the results.
    pub note: Option<Line>,
    /// Statements of the text.
    pub analysis: Analysis,
    /// Shown in the console strip instead of the connection name: the table of a data view.
    pub title: Option<String>,
    /// The statement last sent to the worker from this console.
    pub last_sql: Option<String>,
    /// The data view, when this console shows a table.
    pub data: Option<DataView>,
    /// The open completion popup.
    pub complete: Option<Completion>,
    /// The name an error message pointed at, and the editor version it was shown at. The
    /// underline goes once the text changes.
    pub error_mark: Option<(String, u64)>,
}

impl Console {
    /// A console on `conn` with `text` in its editor and the cursor at `cursor`.
    pub fn new(id: u64, conn: &str, text: &str, cursor: (usize, usize)) -> Console {
        let mut editor = Buffer::from_text(None, text);
        editor.cursor = editor.clamp(cursor);
        Console {
            id,
            conn: conn.to_string(),
            editor,
            results: Vec::new(),
            active: 0,
            busy: None,
            started: None,
            prompt: None,
            note: None,
            analysis: Analysis::default(),
            title: None,
            last_sql: None,
            data: None,
            complete: None,
            error_mark: None,
        }
    }

    /// The statements and colours of the current text, recomputed when the text changed.
    pub fn analysis(&mut self) -> &Analysis {
        let version = self.editor.version();
        if self.analysis.version != Some(version) {
            let text = self.editor.rope.to_string();
            self.analysis = Analysis {
                version: Some(version),
                stmts: sqlsplit::split(&text),
                spans: highlight::tokenize(&text),
            };
        }
        &self.analysis
    }

    /// The statement under the cursor, without caching (for read-only views of the console).
    pub fn statement_text(&self) -> Option<String> {
        let text = self.editor.rope.to_string();
        let stmts = sqlsplit::split(&text);
        sqlsplit::statement_at(&stmts, self.byte_offset_of_cursor()).map(|s| s.text.clone())
    }

    /// The statement under the cursor, as text. `None` in blank space or comments.
    pub fn statement_at_cursor(&mut self) -> Option<String> {
        let offset = self.byte_offset_of_cursor();
        self.analysis();
        sqlsplit::statement_at(&self.analysis.stmts, offset).map(|s| s.text.clone())
    }

    /// Lines (zero based, inclusive) of the statement under the cursor, for the gutter mark.
    pub fn marked_lines(&mut self) -> Option<(usize, usize)> {
        let offset = self.byte_offset_of_cursor();
        self.analysis();
        sqlsplit::statement_at(&self.analysis.stmts, offset).map(|s| (s.start_line, s.end_line))
    }

    /// Byte offset of the cursor in the text.
    pub fn byte_offset_of_cursor(&self) -> usize {
        let index = self.editor.char_index(self.editor.cursor);
        let text = self.editor.rope.to_string();
        text.char_indices()
            .nth(index)
            .map_or(text.len(), |(byte, _)| byte)
    }

    /// The document of the shown tab, mutably.
    pub fn active_doc_mut(&mut self) -> Option<&mut Doc> {
        match self.active_tab_mut()?.body {
            Body::Doc(ref mut doc) => Some(doc),
            _ => None,
        }
    }

    /// The shown result tab, mutably.
    pub fn active_tab_mut(&mut self) -> Option<&mut ResultTab> {
        self.results.get_mut(self.active)
    }

    /// The result tab with `id`.
    pub fn tab_mut(&mut self, id: u64) -> Option<&mut ResultTab> {
        self.results.iter_mut().find(|t| t.id == id)
    }

    /// The grid of the shown tab, if it is a grid.
    pub fn active_grid_mut(&mut self) -> Option<&mut Grid> {
        match self.active_tab_mut()?.body {
            Body::Grid(ref mut grid) => Some(grid),
            Body::Lines(_) | Body::Doc(_) => None,
        }
    }

    /// The last result tab that is a grid.
    pub fn last_grid(&self) -> Option<&Grid> {
        self.results.iter().rev().find_map(|t| match &t.body {
            Body::Grid(grid) => Some(&**grid),
            _ => None,
        })
    }

    /// Replaces the whole text of the editor (the cursor goes to the start).
    pub fn set_text(&mut self, text: &str) {
        self.editor = Buffer::from_text(None, text);
        self.complete = None;
    }

    /// Makes `index` the shown tab (clamped).
    pub fn show(&mut self, index: usize) {
        self.active = index.min(self.results.len().saturating_sub(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_under_the_cursor_is_found_in_a_script() {
        let mut c = Console::new(1, "", "select 1;\nselect 2;\n", (1, 3));
        assert_eq!(c.statement_at_cursor().as_deref(), Some("select 2;"));
        assert_eq!(c.marked_lines(), Some((1, 1)));
        c.editor.cursor = (0, 0);
        assert_eq!(c.statement_at_cursor().as_deref(), Some("select 1;"));
    }

    #[test]
    fn analysis_follows_edits() {
        let mut c = Console::new(1, "", "select 1;", (0, 0));
        assert_eq!(c.analysis().stmts.len(), 1);
        c.editor.move_to((0, 10), false);
        c.editor.insert_text(" select 2;");
        assert_eq!(c.analysis().stmts.len(), 2);
    }
}

//! What the app tells panes about a debug session: marks for the editors (breakpoints and the
//! paused line) and a snapshot for the debug pane. Plain data, so panes need no debugger crate.

use std::collections::HashMap;
use std::path::PathBuf;

/// Breakpoints and the paused line, for the editors' gutters. Lines are zero based.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DebugMarks {
    /// Breakpoint lines per file, with whether the debugger found code there.
    pub breakpoints: HashMap<PathBuf, Vec<(usize, bool)>>,
    /// The file and line where the program is paused.
    pub stopped_at: Option<(PathBuf, usize)>,
}

/// What the debug pane shows. Lines are one based, as people read them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DebugView {
    /// One line: `paused at breakpoint`, `running`, `the program exited with code 0`, …
    pub status: String,
    /// A session runs (it may be paused).
    pub active: bool,
    /// The program is paused: frames and variables are meaningful.
    pub paused: bool,
    /// A remote adapter is waiting for its host connection.
    pub waiting: bool,
    pub frames: Vec<DebugFrame>,
    pub selected_frame: usize,
    pub scopes: Vec<DebugScope>,
    /// The last lines of program and debugger output.
    pub output: Vec<String>,
    /// Every breakpoint: file, line, found by the debugger.
    pub breakpoints: Vec<(PathBuf, usize, bool)>,
}

/// A stack frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugFrame {
    pub name: String,
    pub place: Option<(PathBuf, usize)>,
}

/// A scope of the selected frame and its variables, flattened (children follow their parent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugScope {
    pub name: String,
    /// Not fetched until asked for.
    pub expensive: bool,
    pub rows: Vec<DebugVar>,
}

/// One variable row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugVar {
    pub depth: usize,
    pub name: String,
    pub value: String,
    pub type_name: Option<String>,
    pub expandable: bool,
    pub expanded: bool,
}

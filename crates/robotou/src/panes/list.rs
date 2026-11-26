//! Selection and scrolling shared by the list panes (Problems and Usages).

use std::path::{Path, PathBuf};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget};

/// The selected item and the first visible row of a list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ListCursor {
    /// Index of the selected item.
    pub selected: usize,
    /// First visible row, counting header rows too.
    pub top: usize,
    /// Rows shown at the last render.
    pub page: usize,
}

impl ListCursor {
    /// Moves the selection for Up, Down, PgUp, PgDn, Home and End. Returns false for other keys.
    pub fn handle_key(&mut self, key: &KeyEvent, count: usize) -> bool {
        let last = count.saturating_sub(1);
        let page = self.page.max(1);
        self.selected = match key.code {
            KeyCode::Up => self.selected.saturating_sub(1),
            KeyCode::Down => (self.selected + 1).min(last),
            KeyCode::PageUp => self.selected.saturating_sub(page),
            KeyCode::PageDown => (self.selected + page).min(last),
            KeyCode::Home => 0,
            KeyCode::End => last,
            _ => return false,
        };
        true
    }

    /// Keeps the selection inside a list of `count` items.
    pub fn clamp(&mut self, count: usize) {
        self.selected = self.selected.min(count.saturating_sub(1));
    }
}

/// Draws the rows of a list into `area`, scrolled so that `row` (the row of the selection) is
/// visible, and reverses that row. `cursor.top` and `cursor.page` are updated.
pub fn render_rows(
    area: Rect,
    screen: &mut Buffer,
    rows: Vec<Line<'static>>,
    row: usize,
    cursor: &mut ListCursor,
) {
    let page = area.height.max(1) as usize;
    cursor.page = page;
    if row < cursor.top {
        cursor.top = row;
    } else if row >= cursor.top + page {
        cursor.top = row + 1 - page;
    }
    let visible: Vec<Line> = rows
        .into_iter()
        .enumerate()
        .skip(cursor.top)
        .take(page)
        .map(|(index, line)| {
            if index == row {
                line.style(Style::default().add_modifier(Modifier::REVERSED))
            } else {
                line
            }
        })
        .collect();
    Paragraph::new(visible).render(area, screen);
}

/// Reads the `root` the app stores in a list pane's state.
pub fn root_from_state(state: &serde_json::Value) -> Option<PathBuf> {
    state
        .get("root")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
}

/// `path` relative to `root` when it lies inside it, with `/` separators on every platform.
/// Both paths are also compared in canonical form, so `C:\\Users\\RUNNER~1` matches its long name.
pub fn display_path(path: &Path, root: Option<&Path>) -> String {
    let rel = root.and_then(|root| {
        path.strip_prefix(root)
            .map(Path::to_path_buf)
            .ok()
            .or_else(|| {
                let (p, r) = (path.canonicalize().ok()?, root.canonicalize().ok()?);
                p.strip_prefix(&r).map(Path::to_path_buf).ok()
            })
    });
    let shown = rel.as_deref().unwrap_or(path);
    shown
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
        .replace("//", "/")
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn paths_inside_the_root_are_relative_with_forward_slashes() {
        let root = std::env::temp_dir().join("robotou-display-path");
        let file = root.join("src").join("main.rs");
        assert_eq!(display_path(&file, Some(&root)), "src/main.rs");
    }

    #[test]
    fn paths_outside_the_root_stay_whole() {
        let root = std::env::temp_dir().join("robotou-display-path-a");
        let other = std::env::temp_dir()
            .join("robotou-display-path-b")
            .join("x.rs");
        assert!(display_path(&other, Some(&root)).ends_with("robotou-display-path-b/x.rs"));
    }
}

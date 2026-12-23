//! Selection, scrolling and mouse handling shared by the list panes (Problems, Usages, Debug,
//! Sessions, and the lists of the 2FA and Mail tabs).

use std::path::{Path, PathBuf};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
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
    /// Columns of the list at the last render: a row wider than this is cut.
    pub width: u16,
    /// All rendered rows, including headings.
    pub total: usize,
    /// Last painted header slots, also used by pointer events and tooltips.
    pub sticky: crate::StickyRows,
    /// The scrollbar owns the viewport until navigation resumes.
    pub scrolled: bool,
}

impl ListCursor {
    /// Moves the selection for Up, Down, PgUp, PgDn, Home and End. Returns false for other keys.
    pub fn handle_key(&mut self, key: &KeyEvent, count: usize) -> bool {
        let last = count.saturating_sub(1);
        let page = self.page.max(1);
        self.scrolled = false;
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

/// Items the wheel moves the selection by.
pub const WHEEL_STEP: usize = 3;

/// What the mouse did to a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListMouse {
    /// The selection moved: a click on an item, or the wheel.
    Moved,
    /// A double click on an item, now selected: do what Enter does.
    Activate,
}

impl ListCursor {
    /// A mouse event on a list drawn by [`render_rows`], with the row counted from the top of
    /// the list's area. A click selects the item on that row, a double click also asks to
    /// activate it; the wheel moves the selection by [`WHEEL_STEP`]. `item_rows` holds the row
    /// of each item, in order, so headers and blank rows between them take no clicks. `None`
    /// when the event did nothing to the list.
    pub fn mouse(
        &mut self,
        ev: &MouseEvent,
        double: bool,
        item_rows: &[usize],
    ) -> Option<ListMouse> {
        let slot = usize::from(ev.row);
        if self.sticky.pinned(slot)
            && matches!(
                ev.kind,
                MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
            )
        {
            let row = self.sticky.source(self.top, slot);
            let index = item_rows.partition_point(|&item| item < row);
            let heading = item_rows.get(index) != Some(&row);
            if heading && ev.kind == MouseEventKind::Down(MouseButton::Right) {
                return None;
            }
            self.top = row;
            self.scrolled = heading;
            self.selected = index.min(item_rows.len().saturating_sub(1));
            return Some(ListMouse::Moved);
        }
        let last = item_rows.len().checked_sub(1)?;
        if matches!(
            ev.kind,
            MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            self.scrolled = false;
        }
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let row = self.top + usize::from(ev.row);
                self.selected = item_rows.iter().position(|&r| r == row)?;
                Some(if double {
                    ListMouse::Activate
                } else {
                    ListMouse::Moved
                })
            }
            // A right press selects the item the right-click menu then works on.
            MouseEventKind::Down(MouseButton::Right) => {
                let row = self.top + usize::from(ev.row);
                self.selected = item_rows.iter().position(|&r| r == row)?;
                Some(ListMouse::Moved)
            }
            MouseEventKind::ScrollUp => {
                self.selected = self.selected.saturating_sub(WHEEL_STEP);
                Some(ListMouse::Moved)
            }
            MouseEventKind::ScrollDown => {
                self.selected = (self.selected + WHEEL_STEP).min(last);
                Some(ListMouse::Moved)
            }
            _ => None,
        }
    }
}

/// The command of a list's right-click menu that does what Enter does on the selected item
/// (the right press selected it).
pub const OPEN: &str = "list.open";

/// A right-click menu entry: `key`, `label`, `command`.
pub fn menu_item(key: &str, label: &str, command: &str) -> crate::MenuItem {
    crate::MenuItem {
        key: key.into(),
        label: label.into(),
        command: command.into(),
    }
}

/// The rows of `count` items drawn one per row from `first` on.
pub fn rows_from(first: usize, count: usize) -> Vec<usize> {
    (first..first + count).collect()
}

/// Sets the first row and moves the selection as list wheels do when it leaves the page.
pub fn set_first(cursor: &mut ListCursor, first: usize, item_rows: &[usize]) {
    let last = cursor.total.saturating_sub(cursor.page).min(first);
    cursor.top = last;
    cursor.scrolled = true;
    if item_rows.is_empty() {
        return;
    }
    let bottom = cursor.top.saturating_add(cursor.page.max(1));
    let selected_row = item_rows
        .get(cursor.selected)
        .copied()
        .unwrap_or(item_rows[0]);
    if selected_row < cursor.top {
        cursor.selected = item_rows
            .partition_point(|row| *row < cursor.top)
            .min(item_rows.len() - 1);
    } else if selected_row >= bottom {
        cursor.selected = item_rows
            .partition_point(|row| *row < bottom)
            .saturating_sub(1)
            .min(item_rows.len() - 1);
    }
}

/// The Enter key, which a double click stands for.
pub fn enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
}

/// A mouse event at `row` of a pane, for tests.
/// Draws text and what is typed in it, wrapped to `area` and scrolled so that the cursor shows.
pub fn render_text(area: Rect, buf: &mut Buffer, lines: Vec<Line<'static>>) {
    let wrapped = |lines: Vec<Line<'static>>| {
        Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false })
    };
    let height = usize::from(area.height);
    let typed = lines
        .iter()
        .position(|l| l.spans.iter().any(crate::caret::is_in));
    let (Some(at), false) = (typed, area.is_empty()) else {
        wrapped(lines).render(area, buf);
        return;
    };
    // Enough lines to fill the area down to the cursor's: each takes a row or more.
    let near: Vec<Line> = lines
        .into_iter()
        .skip(at.saturating_sub(height))
        .take(2 * height + 1)
        .collect();
    // Rows the lines can take at most: a wrapped row is at least half full, or holds one long word.
    let width = usize::from(area.width);
    let rows: usize = near.iter().map(|l| 2 * l.width() / width + 2).sum();
    let tall = Rect::new(0, 0, area.width, rows.min(4000) as u16);
    let mut whole = Buffer::empty(tall);
    wrapped(near).render(tall, &mut whole);
    let mut seen = whole.clone();
    let row = crate::caret::take(&mut seen, tall).map_or(0, |p| p.y);
    let top = (row + 1).saturating_sub(area.height);
    for y in 0..area.height.min(tall.height - top) {
        for x in 0..area.width {
            buf[(area.x + x, area.y + y)] = whole[(x, top + y)].clone();
        }
    }
}

#[doc(hidden)]
pub fn mouse_at(kind: MouseEventKind, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column: 2,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

/// A left click at `row` of a pane, for tests.
#[doc(hidden)]
pub fn click_at(row: u16) -> MouseEvent {
    mouse_at(MouseEventKind::Down(MouseButton::Left), row)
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
    cursor.sticky = Default::default();
    let page = area.height.max(1) as usize;
    cursor.page = page;
    cursor.width = area.width;
    cursor.total = rows.len();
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

/// Like render_rows, with depths for every line (including headings) and
/// a separate list of selectable rows. Scrolling past non-interactive rows
/// must not snap back to the last actionable item.
pub fn render_tree_rows(
    area: Rect,
    screen: &mut Buffer,
    mut lines: Vec<Line<'static>>,
    items: &[usize],
    cursor: &mut ListCursor,
    depth: impl Fn(usize) -> usize,
) {
    let page = usize::from(area.height.max(1));
    cursor.page = page;
    cursor.width = area.width;
    cursor.total = lines.len();
    cursor.clamp(items.len());
    cursor.top = cursor.top.min(lines.len().saturating_sub(page));
    cursor.sticky = if cursor.scrolled || items.is_empty() {
        let pins = crate::StickyRows::at(cursor.top, page, lines.len(), depth);
        let first = items.partition_point(|&row| row < cursor.top + pins.len());
        let end = items.partition_point(|&row| row < cursor.top + page);
        if first < end {
            cursor.selected = cursor.selected.clamp(first, end - 1);
        }
        pins
    } else {
        crate::StickyRows::follow(
            &mut cursor.top,
            page,
            lines.len(),
            items[cursor.selected],
            depth,
        )
    };
    for slot in 0..page.min(lines.len().saturating_sub(cursor.top)) {
        let index = cursor.sticky.source(cursor.top, slot);
        let mut line = std::mem::take(&mut lines[index]);
        let rect = Rect::new(area.x, area.y + slot as u16, area.width, 1);
        if cursor.sticky.pinned(slot) {
            let style = cursor.sticky.style(slot, line.style);
            screen.set_style(rect, style);
            line.style = style;
        } else if Some(&index) == items.get(cursor.selected) {
            line = line.style(Style::default().add_modifier(Modifier::REVERSED));
        }
        line.render(rect, screen);
    }
}

/// Widest line of a row's tooltip, and most lines.
const TIP_WIDTH: usize = 80;
const TIP_LINES: usize = 6;

/// The tooltip of the row at `row` of a list drawn by [`render_rows`] from `rows`: the row's
/// whole text when it was cut at the list's width, in lines of at most [`TIP_WIDTH`] columns.
pub fn row_tip(rows: &[Line<'_>], cursor: &ListCursor, row: u16) -> Option<Vec<String>> {
    use unicode_width::UnicodeWidthChar;
    let line = rows.get(cursor.sticky.source(cursor.top, usize::from(row)))?;
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let text = text.trim();
    if cursor.width == 0 || line.width() <= usize::from(cursor.width) || text.is_empty() {
        return cursor.sticky.hint(row.into());
    }
    let mut lines = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > TIP_WIDTH {
            if lines.len() == TIP_LINES {
                lines.last_mut()?.push('…');
                break;
            }
            lines.push(String::new());
            used = 0;
        }
        lines.last_mut()?.push(c);
        used += w;
    }
    if let Some(hint) = cursor.sticky.hint(row.into()) {
        lines.extend(hint);
    }
    Some(lines)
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

#[cfg(test)]
mod tests {
    use super::*;

    use super::mouse_at as mouse;

    #[test]
    fn sticky_group_headers_never_activate_a_hidden_item() {
        let mut cursor = ListCursor::default();
        let items = [1, 2, 3, 4, 5, 6, 8];
        let area = Rect::new(5, 2, 9, 3);
        let draw = |cursor: &mut ListCursor| {
            let lines = [
                "first heading",
                "one",
                "two",
                "three",
                "four",
                "five",
                "six",
                "second",
                "seven",
            ]
            .into_iter()
            .map(Line::raw)
            .collect();
            let mut buf = Buffer::empty(area);
            render_tree_rows(area, &mut buf, lines, &items, cursor, |i| {
                usize::from(items.contains(&i))
            });
            buf
        };
        draw(&mut cursor);
        set_first(&mut cursor, 3, &items);
        let screen = draw(&mut cursor);
        assert_eq!(screen[(area.x, area.y)].symbol(), "f");
        assert_eq!(items[cursor.selected], 4);
        assert!(cursor.sticky.pinned(0));
        assert_eq!(
            cursor.mouse(&click_at(0), true, &items),
            Some(ListMouse::Moved)
        );
        draw(&mut cursor);
        assert_eq!((cursor.top, cursor.selected), (0, 0));
        assert!(!cursor.sticky.pinned(0));
        cursor.handle_key(
            &KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            items.len(),
        );
        draw(&mut cursor);
        assert_eq!(cursor.top, 6);
        assert_eq!(
            cursor.mouse(&click_at(2), true, &items),
            Some(ListMouse::Activate)
        );
        assert_eq!(items[cursor.selected], 8);
    }

    #[test]
    fn clicks_select_items_not_headers_and_the_wheel_moves() {
        // A header at row 0, items at 1 and 2, a header at 3, an item at 4.
        let rows = [1, 2, 4];
        let mut c = ListCursor {
            page: 10,
            ..Default::default()
        };
        let click = MouseEventKind::Down(MouseButton::Left);
        assert_eq!(
            c.mouse(&mouse(click, 4), false, &rows),
            Some(ListMouse::Moved)
        );
        assert_eq!(c.selected, 2);
        assert_eq!(c.mouse(&mouse(click, 3), false, &rows), None, "a header");
        assert_eq!(c.selected, 2);
        assert_eq!(
            c.mouse(&mouse(click, 1), true, &rows),
            Some(ListMouse::Activate)
        );
        assert_eq!(c.selected, 0);
        // Scrolled: the row clicked counts from the first row shown.
        c.top = 2;
        c.mouse(&mouse(click, 0), false, &rows);
        assert_eq!(c.selected, 1);
        c.mouse(&mouse(MouseEventKind::ScrollDown, 0), false, &rows);
        assert_eq!(c.selected, 2, "clamped to the last item");
        c.mouse(&mouse(MouseEventKind::ScrollUp, 0), false, &rows);
        assert_eq!(c.selected, 0);
        assert_eq!(c.mouse(&mouse(click, 0), false, &[]), None, "an empty list");
        assert_eq!(
            c.mouse(&mouse(MouseEventKind::Moved, 0), false, &rows),
            None
        );
    }

    /// Wherever the cursor is in a text longer and wider than the area, it is drawn.
    #[test]
    fn the_cursor_in_a_long_text_is_always_shown() {
        let words = "some words that wrap 和中文字符 averyveryverylongwordwithoutanyspace ";
        let text: String = (0..12).map(|n| format!("{n} {words}\n")).collect();
        for area in [Rect::new(3, 2, 17, 5), Rect::new(0, 0, 30, 1)] {
            let mut shown = Vec::new();
            for at in 0..text.chars().count() {
                let before: String = text.chars().take(at).collect();
                let (row, col) = (
                    before.matches('\n').count(),
                    before.rsplit('\n').next().unwrap().chars().count(),
                );
                let lines: Vec<Line> = text
                    .split('\n')
                    .enumerate()
                    .map(|(r, l)| {
                        if r != row {
                            return Line::raw(l.to_string());
                        }
                        let on = match l.chars().nth(col) {
                            Some(c) if c != ' ' => ratatui::text::Span::styled(
                                c.to_string(),
                                crate::caret::on(Style::default()),
                            ),
                            _ => crate::caret::bar(Style::default()),
                        };
                        Line::from(vec![
                            l.chars().take(col).collect::<String>().into(),
                            on,
                            l.chars().skip(col + 1).collect::<String>().into(),
                        ])
                    })
                    .collect();
                let mut buf = Buffer::empty(Rect::new(0, 0, 40, 10));
                render_text(area, &mut buf, lines);
                let caret = crate::caret::take(&mut buf, area);
                if caret.is_none() {
                    shown.push((at, row, col));
                }
            }
            assert!(shown.is_empty(), "no cursor at {shown:?}");
        }
    }
}

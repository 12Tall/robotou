//! The file tab strip above the editor: one cell row with a tab per open buffer. A tab is
//! ` name [RO] ● × `: the name (with the parent folder when two open files share a name), a dim
//! `[RO]` for read-only buffers, a dot when the text is unsaved, and the close target `×`. When
//! the tabs are wider than the strip it scrolls: `‹` and `›` at the edges show that tabs are
//! hidden, and the active tab is kept in view when it changes.

use std::ops::Range;
use std::path::{Component, Path};

use ratatui::buffer::Buffer as Screen;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use robotou_core::{Ctx, Handled};

use crate::buffer::char_width;
use crate::EditorPane;

/// Cells of the close target at the end of a tab: ` × `.
const CLOSE_CELLS: usize = 3;

/// Style of the tab that is active.
fn active_style() -> Style {
    Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

/// What a click on the strip means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Click {
    /// Switch to the tab at this index.
    Tab(usize),
    /// Close the tab at this index.
    Close(usize),
    /// Scroll the strip back, to the previous tab.
    Back,
    /// Scroll the strip forward, to the next tab.
    Forward,
}

/// What the strip shows of one buffer.
pub struct TabInfo<'a> {
    pub name: String,
    pub path: Option<&'a Path>,
    pub read_only: bool,
    pub dirty: bool,
}

/// The visible part of the strip for one width and scroll offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct View {
    /// The first content cell that is drawn.
    offset: usize,
    /// `‹` is drawn in the first column: tabs are hidden to the left.
    left: bool,
    /// `›` is drawn in the last column: tabs are hidden to the right.
    right: bool,
    /// Content cells that fit between the indicators.
    room: usize,
}

/// The laid-out strip: one entry per cell, and the cell range of each tab.
pub struct Strip {
    cells: Vec<(String, Style)>,
    spans: Vec<Range<usize>>,
}

/// Path components of the folders above `path`, from the root down.
fn parent_parts(path: &Path) -> Vec<String> {
    path.parent()
        .map(|parent| {
            parent
                .components()
                .filter_map(|c| match c {
                    Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The label of each tab. Files that share a name get the last folder of their path after the
/// name (`mod.rs · core`); more folders are added until the labels differ.
fn display_names(items: &[(&str, Option<&Path>)]) -> Vec<String> {
    let mut names: Vec<String> = items.iter().map(|(name, _)| name.to_string()).collect();
    let mut done = vec![false; items.len()];
    for i in 0..items.len() {
        if items[i].1.is_none() || done[i] {
            continue;
        }
        let group: Vec<(usize, Vec<String>)> = items
            .iter()
            .enumerate()
            .filter_map(|(j, (name, path))| {
                let path = (*name == items[i].0).then_some(*path).flatten()?;
                Some((j, parent_parts(path)))
            })
            .collect();
        for (j, _) in &group {
            done[*j] = true;
        }
        if group.len() < 2 {
            continue;
        }
        let deepest = group
            .iter()
            .map(|(_, parts)| parts.len())
            .max()
            .unwrap_or(0);
        let mut depth = 1;
        let labels = loop {
            let labels: Vec<String> = group
                .iter()
                .map(|(j, parts)| {
                    let name = items[*j].0;
                    if parts.is_empty() {
                        return name.to_string();
                    }
                    let from = parts.len().saturating_sub(depth);
                    format!("{name} · {}", parts[from..].join("/"))
                })
                .collect();
            let unique = labels
                .iter()
                .all(|label| labels.iter().filter(|other| *other == label).count() == 1);
            if unique || depth >= deepest {
                break labels;
            }
            depth += 1;
        };
        for ((j, _), label) in group.iter().zip(labels) {
            names[*j] = label;
        }
    }
    names
}

impl Strip {
    /// The strip for `items`, with the tab at `active` highlighted.
    pub fn build(items: &[TabInfo<'_>], active: usize) -> Strip {
        let pairs: Vec<(&str, Option<&Path>)> =
            items.iter().map(|t| (t.name.as_str(), t.path)).collect();
        let names = display_names(&pairs);
        let mut cells = Vec::new();
        let mut spans = Vec::new();
        for (i, (item, name)) in items.iter().zip(&names).enumerate() {
            let start = cells.len();
            let on = i == active;
            let name_style = if on {
                active_style()
            } else {
                Style::default().fg(Color::Gray)
            };
            let mark = if on {
                active_style()
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let dot = if on {
                active_style()
            } else {
                Style::default().fg(Color::Yellow)
            };
            push_text(&mut cells, &format!(" {name}"), name_style);
            if item.read_only {
                push_text(&mut cells, " [RO]", mark);
            }
            if item.dirty {
                push_text(&mut cells, " ●", dot);
            }
            push_text(&mut cells, " × ", mark);
            spans.push(start..cells.len());
        }
        Strip { cells, spans }
    }

    /// Width of the whole strip in cells.
    fn total(&self) -> usize {
        self.cells.len()
    }

    /// The scroll state for `width` cells: clamped to the strip, with the indicators it needs.
    fn view(&self, width: usize, offset: usize) -> View {
        let total = self.total();
        if width == 0 {
            return View {
                offset: 0,
                left: false,
                right: false,
                room: 0,
            };
        }
        if total <= width {
            return View {
                offset: 0,
                left: false,
                right: false,
                room: width,
            };
        }
        let offset = offset.min(total + 1 - width);
        let left = offset > 0;
        let room = width - usize::from(left);
        let right = offset + room < total;
        View {
            offset,
            left,
            right,
            room: room - usize::from(right),
        }
    }

    /// The offset that shows the tab at `active` completely, moving as little as possible.
    pub fn reveal(&self, width: usize, offset: usize, active: usize) -> usize {
        let Some(tab) = self.spans.get(active) else {
            return self.view(width, offset).offset;
        };
        let mut at = self.view(width, offset).offset;
        if tab.start < at {
            at = tab.start;
        }
        while at < tab.start && tab.end > at + self.view(width, at).room {
            at += 1;
        }
        self.view(width, at).offset
    }

    /// The offset one tab back (`forward` false) or forward from `offset`.
    pub fn scroll_offset(&self, offset: usize, forward: bool) -> usize {
        if forward {
            self.spans
                .iter()
                .map(|s| s.start)
                .find(|&start| start > offset)
                .unwrap_or(self.total())
        } else {
            self.spans
                .iter()
                .map(|s| s.start)
                .filter(|&start| start < offset)
                .max()
                .unwrap_or(0)
        }
    }

    /// What a press at `column` of a strip `width` cells wide, scrolled to `offset`, means.
    pub fn click(&self, width: usize, offset: usize, column: usize) -> Option<Click> {
        let view = self.view(width, offset);
        if view.left && column == 0 {
            return Some(Click::Back);
        }
        if view.right && column + 1 == width {
            return Some(Click::Forward);
        }
        let first = usize::from(view.left);
        if column < first || column >= first + view.room {
            return None;
        }
        let content = view.offset + (column - first);
        let index = self.spans.iter().position(|s| s.contains(&content))?;
        let end = self.spans[index].end;
        if content + CLOSE_CELLS >= end {
            Some(Click::Close(index))
        } else {
            Some(Click::Tab(index))
        }
    }

    /// Draws the strip into the one-row `area`, scrolled to `offset`.
    pub fn paint(&self, area: Rect, screen: &mut Screen, offset: usize) {
        let width = usize::from(area.width);
        if width == 0 || area.height == 0 {
            return;
        }
        let view = self.view(width, offset);
        let indicator = Style::default().add_modifier(Modifier::BOLD);
        if view.left {
            put(screen, area, 0, "‹", indicator);
        }
        if view.right {
            put(screen, area, width - 1, "›", indicator);
        }
        let first = usize::from(view.left);
        for k in 0..view.room {
            let Some((symbol, style)) = self.cells.get(view.offset + k) else {
                break;
            };
            put(screen, area, first + k, symbol, *style);
        }
    }
}

/// Appends the cells of `text`, two cells for a wide char (the second one empty).
fn push_text(cells: &mut Vec<(String, Style)>, text: &str, style: Style) {
    for c in text.chars() {
        cells.push((c.to_string(), style));
        if char_width(c) == 2 {
            cells.push((String::new(), style));
        }
    }
}

/// Sets the cell at `column` of the strip row.
fn put(screen: &mut Screen, area: Rect, column: usize, symbol: &str, style: Style) {
    let x = area.x.saturating_add(column as u16);
    if let Some(cell) = screen.cell_mut((x, area.y)) {
        cell.set_symbol(symbol).set_style(style);
    }
}

impl EditorPane {
    /// Rows above the text that belong to the strip: one while a buffer is open.
    pub(crate) fn strip_rows(&self) -> u16 {
        u16::from(!self.buffers.is_empty())
    }

    /// Rows above the text: the strip, then the find, replace and go-to bars.
    pub(crate) fn head_rows(&self) -> u16 {
        self.strip_rows() + self.bar_rows()
    }

    /// The strip of the open buffers.
    pub(crate) fn strip(&self) -> Strip {
        let items: Vec<TabInfo<'_>> = self
            .buffers
            .iter()
            .map(|b| TabInfo {
                name: b.name(),
                path: b.path.as_deref(),
                read_only: b.read_only,
                dirty: b.dirty(),
            })
            .collect();
        Strip::build(&items, self.active)
    }

    /// Draws the strip into its row. The strip scrolls to the active tab when that changed,
    /// and otherwise keeps the scroll the user set with the arrows.
    pub(crate) fn draw_strip(&mut self, area: Rect, screen: &mut Screen) {
        let strip = self.strip();
        let width = usize::from(area.width);
        if self.strip_shown != Some(self.active) {
            self.strip_offset = strip.reveal(width, self.strip_offset, self.active);
            self.strip_shown = Some(self.active);
        }
        self.strip_offset = strip.view(width, self.strip_offset).offset;
        self.strip_width = width;
        strip.paint(area, screen, self.strip_offset);
    }

    /// Mouse on the strip row: a click switches, closes (× or middle button) or scrolls, and
    /// the wheel moves to the previous or next tab.
    pub(crate) fn strip_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        let strip = self.strip();
        let click = strip.click(self.strip_width, self.strip_offset, usize::from(ev.column));
        match (ev.kind, click) {
            (MouseEventKind::ScrollUp, _) => self.step_tab(-1),
            (MouseEventKind::ScrollDown, _) => self.step_tab(1),
            (MouseEventKind::Down(MouseButton::Left), Some(Click::Back)) => {
                self.strip_offset = strip.scroll_offset(self.strip_offset, false);
            }
            (MouseEventKind::Down(MouseButton::Left), Some(Click::Forward)) => {
                self.strip_offset = strip.scroll_offset(self.strip_offset, true);
            }
            (MouseEventKind::Down(MouseButton::Left), Some(Click::Tab(i))) => self.activate(i),
            (MouseEventKind::Down(MouseButton::Left), Some(Click::Close(i)))
            | (MouseEventKind::Down(MouseButton::Middle), Some(Click::Tab(i) | Click::Close(i))) => {
                self.close_at(i, ctx)
            }
            _ => {}
        }
        Handled::Yes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn info(name: &str, path: Option<&str>) -> (String, Option<PathBuf>) {
        (name.to_string(), path.map(PathBuf::from))
    }

    fn names(items: &[(String, Option<PathBuf>)]) -> Vec<String> {
        let pairs: Vec<(&str, Option<&Path>)> = items
            .iter()
            .map(|(n, p)| (n.as_str(), p.as_deref()))
            .collect();
        display_names(&pairs)
    }

    #[test]
    fn duplicate_names_get_their_parent_folder() {
        let items = [
            info("mod.rs", Some("/src/core/mod.rs")),
            info("mod.rs", Some("/src/ui/mod.rs")),
            info("main.rs", Some("/src/main.rs")),
        ];
        assert_eq!(
            names(&items),
            vec!["mod.rs · core", "mod.rs · ui", "main.rs"]
        );
    }

    #[test]
    fn duplicates_add_folders_until_they_differ_and_untitled_stays() {
        let items = [
            info("mod.rs", Some("/a/x/mod.rs")),
            info("mod.rs", Some("/b/x/mod.rs")),
            info("untitled", None),
            info("untitled", None),
        ];
        assert_eq!(
            names(&items),
            vec!["mod.rs · a/x", "mod.rs · b/x", "untitled", "untitled"]
        );
    }

    fn tab(name: &str, dirty: bool, read_only: bool) -> TabInfo<'static> {
        TabInfo {
            name: name.to_string(),
            path: None,
            read_only,
            dirty,
        }
    }

    #[test]
    fn strip_text_has_markers_and_a_close_target() {
        let items = [tab("a.rs", true, false), tab("diff", false, true)];
        let strip = Strip::build(&items, 1);
        let text: String = strip.cells.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(text, " a.rs ● ×  diff [RO] × ");
    }

    #[test]
    fn overflow_scrolls_to_keep_the_active_tab_and_shows_arrows() {
        let items: Vec<TabInfo> = (0..6)
            .map(|i| tab(&format!("file{i}.rs"), false, false))
            .collect();
        let strip = Strip::build(&items, 5);
        // Each tab is 11 cells: " fileN.rs × ".
        let offset = strip.reveal(20, 0, 5);
        assert!(offset > 0, "the last tab is off the start of the strip");
        let view = strip.view(20, offset);
        assert!(view.left, "tabs are hidden to the left");
        assert!(!view.right, "the last tab is the end of the strip");
        let tab = strip.spans[5].clone();
        assert!(
            tab.end <= view.offset + view.room,
            "the active tab is visible"
        );
        let first = strip.view(20, 0);
        assert!(first.right && !first.left);
    }

    #[test]
    fn clicks_map_to_switch_close_and_scroll() {
        let items = [tab("a.rs", false, false), tab("b.rs", false, false)];
        let strip = Strip::build(&items, 0);
        // " a.rs × " is cells 0..8, " b.rs × " is 8..16.
        assert_eq!(strip.click(40, 0, 2), Some(Click::Tab(0)));
        assert_eq!(
            strip.click(40, 0, 6),
            Some(Click::Close(0)),
            "the × of a.rs"
        );
        assert_eq!(strip.click(40, 0, 13), Some(Click::Close(1)));
        assert_eq!(strip.click(40, 0, 12), Some(Click::Tab(1)));
        assert_eq!(strip.click(40, 0, 30), None, "past the tabs");
    }

    #[test]
    fn arrows_are_clickable_only_when_tabs_are_hidden() {
        let items: Vec<TabInfo> = (0..6)
            .map(|i| tab(&format!("file{i}.rs"), false, false))
            .collect();
        let strip = Strip::build(&items, 5);
        let offset = strip.reveal(20, 0, 5);
        assert_eq!(strip.click(20, offset, 0), Some(Click::Back));
        assert_eq!(strip.click(20, 0, 19), Some(Click::Forward));
        assert_eq!(strip.click(20, 0, 0), Some(Click::Tab(0)));
        let back = strip.scroll_offset(offset, false);
        assert!(back < offset);
        assert_eq!(strip.scroll_offset(0, true), strip.spans[1].start);
    }
}

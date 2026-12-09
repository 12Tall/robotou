//! Inline cells (one per terminal column slot) and greedy word wrapping. Break opportunities are
//! spaces and the boundaries next to wide (CJK) characters; a word longer than the width is
//! broken hard.

use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::style::Style;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::layout::SpanRef;

/// One character with its style and the link or field it belongs to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cell {
    pub ch: char,
    pub width: usize,
    pub style: Style,
    pub r: Option<SpanRef>,
}

impl Cell {
    pub fn new(ch: char, style: Style, r: Option<SpanRef>) -> Self {
        Self {
            ch,
            width: UnicodeWidthChar::width(ch).unwrap_or(0),
            style,
            r,
        }
    }

    pub fn is_space(&self) -> bool {
        self.ch == ' '
    }
}

/// Display width of a string.
pub fn text_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

pub fn cells_width(cells: &[Cell]) -> usize {
    cells.iter().map(|c| c.width).sum()
}

/// The plain text of cells, with spaces collapsed to one and trimmed at both ends.
pub fn cells_text(cells: &[Cell]) -> String {
    let text: String = cells.iter().map(|c| c.ch).collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cells for `s`, all with the same style and reference.
pub fn cells_of(s: &str, style: Style, r: Option<SpanRef>) -> Vec<Cell> {
    s.chars().map(|ch| Cell::new(ch, style, r)).collect()
}

/// Greedy wrap of `cells` to `width` columns. Leading and trailing spaces of each line are dropped.
/// A single cell wider than `width` still gets its own line.
pub fn wrap(cells: &[Cell], width: usize) -> Vec<Vec<Cell>> {
    wrap_inner(cells, width, None).expect("an uncancelled wrap")
}

pub(crate) fn wrap_cancellable(
    cells: &[Cell],
    width: usize,
    cancel: &AtomicBool,
) -> Option<Vec<Vec<Cell>>> {
    wrap_inner(cells, width, Some(cancel))
}

fn wrap_inner(cells: &[Cell], width: usize, cancel: Option<&AtomicBool>) -> Option<Vec<Vec<Cell>>> {
    let width = width.max(1);
    let n = cells.len();
    let mut lines = Vec::new();
    let mut start = skip_spaces(cells, 0, cancel)?;
    while start < n {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return None;
        }
        let mut used = 0;
        let mut i = start;
        while i < n && (i == start || used + cells[i].width <= width) {
            used += cells[i].width;
            i += 1;
        }
        if i == n {
            lines.push(trim_end(&cells[start..n]));
            break;
        }
        let end = (start + 1..=i)
            .rev()
            .find(|&j| breakable(cells, j))
            .unwrap_or(i);
        lines.push(trim_end(&cells[start..end]));
        start = skip_spaces(cells, end, cancel)?;
    }
    Some(lines)
}

/// Whether a line may end just before `j` (`j > 0`).
fn breakable(cells: &[Cell], j: usize) -> bool {
    if cells[j].width == 0 {
        return false;
    }
    let before = &cells[j - 1];
    before.is_space() || before.width == 2 || cells[j].width == 2
}

fn skip_spaces(cells: &[Cell], mut i: usize, cancel: Option<&AtomicBool>) -> Option<usize> {
    while i < cells.len() && cells[i].is_space() {
        if i.is_multiple_of(256) && cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return None;
        }
        i += 1;
    }
    Some(i)
}

pub fn trim_end(cells: &[Cell]) -> Vec<Cell> {
    let mut end = cells.len();
    while end > 0 && cells[end - 1].is_space() {
        end -= 1;
    }
    cells[..end].to_vec()
}

/// Groups cells into spans of equal style and reference.
pub fn spans_of(cells: &[Cell]) -> Vec<(String, Style, Option<SpanRef>)> {
    let mut spans: Vec<(String, Style, Option<SpanRef>)> = Vec::new();
    for c in cells {
        match spans.last_mut() {
            Some((text, style, r)) if *style == c.style && *r == c.r => text.push(c.ch),
            _ => spans.push((c.ch.to_string(), c.style, c.r)),
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(s: &str) -> Vec<Cell> {
        cells_of(s, Style::default(), None)
    }

    fn texts(lines: &[Vec<Cell>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.iter().map(|c| c.ch).collect())
            .collect()
    }

    #[test]
    fn breaks_at_spaces_and_drops_them() {
        let lines = wrap(&plain("the quick brown fox"), 10);
        assert_eq!(texts(&lines), vec!["the quick", "brown fox"]);
    }

    #[test]
    fn hard_breaks_long_words() {
        let lines = wrap(&plain("abcdefghij"), 4);
        assert_eq!(texts(&lines), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn cjk_counts_two_columns_and_breaks_between_characters() {
        let lines = wrap(&plain("中文字符串"), 5);
        assert_eq!(texts(&lines), vec!["中文", "字符", "串"]);
        for line in &lines {
            assert!(cells_width(line) <= 5);
        }
    }

    #[test]
    fn spans_group_equal_styles() {
        let bold = Style::default().add_modifier(ratatui::style::Modifier::BOLD);
        let mut cells = cells_of("ab", bold, None);
        cells.extend(cells_of("cd", Style::default(), None));
        let spans = spans_of(&cells);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].0, "ab");
        assert_eq!(spans[1].0, "cd");
    }
}

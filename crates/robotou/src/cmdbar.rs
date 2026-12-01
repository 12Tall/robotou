//! Layout of the command bar's text: rows as it wraps at the screen width and at its newlines,
//! and where the cursor is among them. Nothing here draws.

use std::ops::Range;

use unicode_width::UnicodeWidthChar;

/// Columns a character takes; a control character (a tab, say) takes one.
fn width(c: char) -> usize {
    c.width().unwrap_or(1)
}

/// The rows of `text` in `columns` columns: char ranges into `text`. A newline ends its row
/// and belongs to none; a row that is full continues on the next. There is always one row.
pub fn rows(text: &[char], columns: usize) -> Vec<Range<usize>> {
    let columns = columns.max(1);
    let mut out = Vec::new();
    let (mut start, mut used) = (0, 0);
    for (i, &c) in text.iter().enumerate() {
        if c == '\n' {
            out.push(start..i);
            start = i + 1;
            used = 0;
            continue;
        }
        let w = width(c);
        if used + w > columns && used > 0 {
            out.push(start..i);
            start = i;
            used = 0;
        }
        used += w;
    }
    out.push(start..text.len());
    out
}

/// The row and column of `cursor` (a char index) among `rows`. At the joint of two wrapped
/// rows the cursor is at the start of the second.
pub fn cursor(text: &[char], rows: &[Range<usize>], cursor: usize) -> (usize, usize) {
    let row = rows.iter().rposition(|r| r.start <= cursor).unwrap_or(0);
    let start = rows[row].start;
    let column = text[start..cursor.min(text.len()).max(start)]
        .iter()
        .map(|&c| width(c))
        .sum();
    (row, column)
}

/// The start of the line (between newlines) the cursor is on, and its end.
pub fn line_bounds(text: &[char], cursor: usize) -> (usize, usize) {
    let start = text[..cursor]
        .iter()
        .rposition(|&c| c == '\n')
        .map_or(0, |i| i + 1);
    let end = text[cursor..]
        .iter()
        .position(|&c| c == '\n')
        .map_or(text.len(), |i| cursor + i);
    (start, end)
}

/// The cursor moved to the line above (`up`) or below, at the same place in it as far as it
/// goes. `None` on the first (or last) line: there the key browses the history instead.
pub fn vertical(text: &[char], cursor: usize, up: bool) -> Option<usize> {
    let (start, end) = line_bounds(text, cursor);
    let column = cursor - start;
    if up {
        if start == 0 {
            return None;
        }
        let (above, above_end) = line_bounds(text, start - 1);
        Some((above + column).min(above_end))
    } else {
        if end == text.len() {
            return None;
        }
        let (below, below_end) = line_bounds(text, end + 1);
        Some((below + column).min(below_end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    fn texts(text: &[char], rows: &[Range<usize>]) -> Vec<String> {
        rows.iter()
            .map(|r| text[r.clone()].iter().collect())
            .collect()
    }

    #[test]
    fn rows_wrap_at_the_width_and_end_at_newlines() {
        let text = chars("abcdefg\nhi\n");
        let rows = rows(&text, 3);
        assert_eq!(texts(&text, &rows), ["abc", "def", "g", "hi", ""]);
        assert_eq!(cursor(&text, &rows, 3), (1, 0), "a joint: the next row");
        assert_eq!(cursor(&text, &rows, 7), (2, 1), "before the newline");
        assert_eq!(cursor(&text, &rows, 11), (4, 0), "after the last newline");
        // Wide characters take two columns and never split.
        let wide = chars("a你好");
        let rows = super::rows(&wide, 3);
        assert_eq!(texts(&wide, &rows), ["a你", "好"]);
        assert_eq!(cursor(&wide, &rows, 1), (0, 1));
        assert_eq!(cursor(&wide, &rows, 3), (1, 2), "after a wide character");
        let empty = super::rows(&[], 5);
        assert_eq!((empty.len(), empty[0].clone()), (1, 0..0), "always one row");
    }

    #[test]
    fn up_and_down_move_between_lines_until_the_first_and_last() {
        let text = chars("select *\nfrom t\nwhere x");
        assert_eq!(vertical(&text, 3, true), None);
        assert_eq!(vertical(&text, 3, false), Some(12));
        assert_eq!(
            vertical(&text, 8, false),
            Some(15),
            "kept within the shorter line"
        );
        assert_eq!(vertical(&text, 18, true), Some(11));
        assert_eq!(vertical(&text, 18, false), None);
        assert_eq!(line_bounds(&text, 12), (9, 15));
    }
}

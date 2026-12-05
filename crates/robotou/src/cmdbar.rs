//! Layout of a long message: rows as it wraps at the screen width and at its newlines.
//! Nothing here draws.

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
        // Wide characters take two columns and never split.
        let wide = chars("a你好");
        let rows = super::rows(&wide, 3);
        assert_eq!(texts(&wide, &rows), ["a你", "好"]);
        let empty = super::rows(&[], 5);
        assert_eq!((empty.len(), empty[0].clone()), (1, 0..0), "always one row");
    }
}

//! Text measured as the terminal draws it: a Chinese or Japanese character takes two cells, a
//! combining one none.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// The cells `text` takes.
pub fn width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// `text` cut to `width` cells, with `…` when cut.
pub fn cut(text: &str, width: usize) -> String {
    if self::width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let end = char_at(text, width - 1);
    format!("{}…", text.chars().take(end).collect::<String>())
}

/// `text` (one line) in rows of at most `width` cells, as char ranges; a character wider than that
/// has a row of its own. One empty row for an empty text.
pub fn rows(text: &str, width: usize) -> Vec<std::ops::Range<usize>> {
    let mut rows = Vec::new();
    let (mut start, mut used, mut end) = (0, 0, 0);
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width && end > start {
            rows.push(start..end);
            (start, used) = (end, 0);
        }
        used += w;
        end += 1;
    }
    rows.push(start..end);
    rows
}

/// The index of the character drawn at cell `column` of `text`; the number of characters when the
/// text ends before it. So many characters also fit in `column` cells.
pub fn char_at(text: &str, column: usize) -> usize {
    let mut used = 0;
    text.chars()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= column
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_characters_take_two_cells() {
        assert_eq!(width("a中b"), 4);
        assert_eq!(cut("中文字", 6), "中文字");
        assert_eq!(cut("中文字", 5), "中文…");
        assert_eq!(cut("中文字", 4), "中…");
        assert_eq!(cut("中文字", 0), "");
        assert_eq!(rows("a中文b", 3), [0..2, 2..4]);
        assert_eq!(rows("中文", 1), [0..1, 1..2]);
        assert_eq!(rows("", 4), vec![std::ops::Range { start: 0, end: 0 }]);
        // Cells:  a0 中1-2 b3, then past the end.
        let at: Vec<usize> = (0..6).map(|c| char_at("a中b", c)).collect();
        assert_eq!(at, [0, 1, 1, 2, 3, 3]);
    }
}

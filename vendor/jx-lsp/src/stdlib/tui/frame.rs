//! Compare a complete frame to the last successfully written rows.
extern crate alloc;
use self::alloc::{borrow::ToOwned, format, string::String, vec::Vec};
use super::layout::fit;

pub(super) type Rows = Vec<(String, u8)>;

pub(super) fn diff(
    text: &str,
    colors: &[u8],
    width: usize,
    height: usize,
    use_color: bool,
    previous: &Rows,
) -> (String, Rows) {
    let mut out = String::new();
    let rows: Vec<_> = text
        .split('\n')
        .take(height)
        .enumerate()
        .map(|(i, line)| {
            let color = if use_color {
                colors.get(i).copied().unwrap_or(0)
            } else {
                0
            };
            (fit(line, width, ' ').trim_end().to_owned(), color)
        })
        .collect();
    let empty = (String::new(), 0);
    for i in 0..rows.len().max(previous.len()) {
        let (row, color) = rows.get(i).unwrap_or(&empty);
        let (old, prev) = previous.get(i).unwrap_or(&empty);
        if row == old && color == prev {
            continue;
        }
        // For unchanged ASCII styles move directly to the changed cells.
        // Repaint wide text as a whole to avoid splitting a double cell.
        let mut first = 0;
        let mut end = row.len();
        if color == prev && old.is_ascii() && row.is_ascii() {
            first = old
                .bytes()
                .zip(row.bytes())
                .take_while(|(x, y)| x == y)
                .count();
            if old.len() == row.len() {
                end -= old
                    .bytes()
                    .rev()
                    .zip(row.bytes().rev())
                    .take_while(|(x, y)| x == y)
                    .count();
            }
        }
        out.push_str(&format!("\x1b[{};{}H", i + 1, first + 1));
        if old.len() > row.len() || !old.is_ascii() || !row.is_ascii() {
            out.push_str("\x1b[K")
        }
        if *color > 0 {
            let code = 30 + (color - 1) % 8;
            let bold = if *color > 8 { "1;" } else { "" };
            out.push_str(&format!("\x1b[{bold}{code}m"));
        }
        out.push_str(&row[first..end]);
        if *color > 0 {
            out.push_str("\x1b[0m")
        }
    }
    (out, rows)
}

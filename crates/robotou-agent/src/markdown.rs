//! Light markdown for chat replies, drawn as ratatui lines that wrap to the pane width.
//!
//! Supported: `#` headings (bold), `**bold**`, `` `code` `` (a code colour), fenced ``` blocks
//! (dim background, never wrapped: long lines are clipped), `-`, `*` and `1.` lists with a hanging
//! indent, and `>` quotes (dim). Everything else is plain text. User messages use [`plain`].

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

/// Style of inline code.
pub fn code_style() -> Style {
    Style::default().fg(Color::Yellow)
}

/// Style of the lines inside a fenced block.
pub fn fence_style() -> Style {
    Style::default().fg(Color::White).bg(Color::DarkGray)
}

/// Style of quotes and other secondary text.
pub fn dim_style() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// One styled character.
type Cell = (char, Style);

/// Renders `text` as markdown. The first visual row starts with `first`; every other row is
/// indented by the same number of cells as `first`.
pub fn render(text: &str, width: usize, first: Span<'static>) -> Vec<Line<'static>> {
    render_with(text, width, first, true)
}

/// Renders `text` as plain text with the same wrapping and prefix rules as [`render`].
pub fn plain(text: &str, width: usize, first: Span<'static>) -> Vec<Line<'static>> {
    render_with(text, width, first, false)
}

fn render_with(
    text: &str,
    width: usize,
    first: Span<'static>,
    markdown: bool,
) -> Vec<Line<'static>> {
    let prefix_w = first.content.chars().count();
    let body_w = width.saturating_sub(prefix_w).max(1);
    // Rows of cells, before the prefix is added.
    let mut rows: Vec<(Vec<Cell>, bool)> = Vec::new(); // (cells, is_code)
    let mut in_code = false;
    for raw in text.lines() {
        let trimmed = raw.trim_start();
        if markdown && trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            let cells: Vec<Cell> = raw.chars().map(|c| (c, fence_style())).collect();
            rows.push((clip(cells, body_w), true));
            continue;
        }
        if raw.trim().is_empty() {
            rows.push((Vec::new(), false));
            continue;
        }
        let (hang, marker, body, base) = if markdown {
            block_parts(raw)
        } else {
            (0, Vec::new(), raw.to_string(), Style::default())
        };
        let mut cells: Vec<Cell> = marker;
        let body_cells = if markdown {
            inline(&body, base)
        } else {
            body.chars().map(|c| (c, base)).collect()
        };
        cells.extend(body_cells);
        for row in wrap(&cells, body_w, hang) {
            rows.push((row, false));
        }
    }
    let mut out = Vec::with_capacity(rows.len());
    for (i, (cells, is_code)) in rows.into_iter().enumerate() {
        let lead = if i == 0 {
            first.clone()
        } else {
            Span::raw(" ".repeat(prefix_w))
        };
        let mut spans = vec![lead];
        spans.extend(to_spans(&cells));
        if is_code && width > prefix_w {
            // Fill the code background to the full width.
            let used: usize = cells.iter().map(|(c, _)| cell_width(*c)).sum();
            let fill = body_w.saturating_sub(used);
            if fill > 0 {
                spans.push(Span::styled(" ".repeat(fill), fence_style()));
            }
        }
        out.push(Line::from(spans));
    }
    if out.is_empty() {
        out.push(Line::from(first));
    }
    out
}

/// Parts of a markdown block line: the hanging indent for wrapped rows, the marker cells (the
/// indent of the line, then its bullet, number or quote bar), the text after the marker and its
/// base style.
fn block_parts(raw: &str) -> (usize, Vec<Cell>, String, Style) {
    let indent = raw.chars().take_while(|c| *c == ' ').count();
    let rest = &raw[indent..];
    let cells =
        |text: &str, style: Style| -> Vec<Cell> { text.chars().map(|c| (c, style)).collect() };
    if let Some(level) = heading_level(rest) {
        let text = rest[level..].trim_start().to_string();
        let bold = Style::default().add_modifier(Modifier::BOLD);
        return (0, Vec::new(), text, bold);
    }
    if let Some(text) = rest.strip_prefix("> ").or_else(|| rest.strip_prefix('>')) {
        let marker = format!("{}│ ", " ".repeat(indent));
        return (
            indent + 2,
            cells(&marker, dim_style()),
            text.trim_start().to_string(),
            dim_style(),
        );
    }
    for bullet in ["- ", "* ", "+ "] {
        if let Some(text) = rest.strip_prefix(bullet) {
            let marker = format!("{}• ", " ".repeat(indent));
            return (
                indent + 2,
                cells(&marker, Style::default()),
                text.to_string(),
                Style::default(),
            );
        }
    }
    if let Some((number, text)) = numbered(rest) {
        let marker = format!("{}{number}. ", " ".repeat(indent));
        let hang = marker.chars().count();
        return (
            hang,
            cells(&marker, Style::default()),
            text.to_string(),
            Style::default(),
        );
    }
    (0, Vec::new(), raw.to_string(), Style::default())
}

/// The number of `#` of an ATX heading followed by a space, if the line is one.
fn heading_level(text: &str) -> Option<usize> {
    let hashes = text.chars().take_while(|c| *c == '#').count();
    let after = text[hashes..].chars().next();
    (1..=6)
        .contains(&hashes)
        .then_some(hashes)
        .filter(|_| after == Some(' '))
}

/// `1. text` gives `("1", "text")`.
fn numbered(text: &str) -> Option<(&str, &str)> {
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = &text[digits..];
    rest.strip_prefix(". ").map(|body| (&text[..digits], body))
}

/// Splits inline markup into styled cells: `**bold**` and `` `code` ``. Unmatched markers are
/// kept as text.
fn inline(text: &str, base: Style) -> Vec<Cell> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut bold = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '*' && chars.get(i + 1) == Some(&'*') {
            let closes = chars[i + 2..].windows(2).any(|w| w == ['*', '*']);
            if bold || closes {
                bold = !bold;
                i += 2;
                continue;
            }
        }
        if c == '`' {
            if let Some(len) = chars[i + 1..].iter().position(|&x| x == '`') {
                for &code in &chars[i + 1..i + 1 + len] {
                    out.push((code, code_style()));
                }
                i += len + 2;
                continue;
            }
        }
        let mut style = base;
        if bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        out.push((c, style));
        i += 1;
    }
    out
}

/// Cuts a code row to `width` cells.
fn clip(cells: Vec<Cell>, width: usize) -> Vec<Cell> {
    let mut used = 0;
    let mut out = Vec::new();
    for cell in cells {
        let w = cell_width(cell.0);
        if used + w > width {
            break;
        }
        used += w;
        out.push(cell);
    }
    out
}

/// Breaks cells into rows of at most `width` cells, at spaces when possible. Rows after the first
/// start with `hang` spaces. The leading indent of a row is never a break point.
fn wrap(cells: &[Cell], width: usize, hang: usize) -> Vec<Vec<Cell>> {
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    // Cells of the row being built, and the indent that row starts with.
    let mut row: Vec<Cell> = Vec::new();
    // The first row keeps the indent its marker has; later rows get `hang`.
    let mut indent = cells.iter().take_while(|(c, _)| *c == ' ').count();
    let mut row_w = 0;
    // Index in `row` of the last space that may break the row.
    let mut break_at: Option<usize> = None;
    for &cell in cells {
        let w = cell_width(cell.0);
        if row_w + w > width && row.len() > indent && cell.0 == ' ' {
            // A space that does not fit ends the row; it is not carried to the next one.
            rows.push(std::mem::take(&mut row));
            row = spaces(hang);
            indent = hang;
            row_w = hang;
            break_at = None;
            continue;
        }
        if row_w + w > width && row.len() > indent {
            match break_at {
                Some(at) => {
                    let tail = row.split_off(at + 1);
                    row.pop(); // the space the row breaks at
                    rows.push(std::mem::take(&mut row));
                    row = spaces(hang);
                    row.extend(tail);
                }
                None => {
                    rows.push(std::mem::take(&mut row));
                    row = spaces(hang);
                }
            }
            indent = if rows.is_empty() { 0 } else { hang };
            row_w = row.iter().map(|(c, _)| cell_width(*c)).sum();
            break_at = row
                .iter()
                .rposition(|(c, _)| *c == ' ')
                .filter(|&at| at >= indent);
        }
        if cell.0 == ' ' && row.len() > indent {
            break_at = Some(row.len());
        }
        row.push(cell);
        row_w += w;
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    rows
}

/// `n` plain spaces as cells.
fn spaces(n: usize) -> Vec<Cell> {
    std::iter::repeat_n((' ', Style::default()), n).collect()
}

fn cell_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(1)
}

/// Groups equal-style cells into spans.
fn to_spans(cells: &[Cell]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut text = String::new();
    let mut style = None;
    for &(c, s) in cells {
        if style != Some(s) {
            if let Some(prev) = style {
                spans.push(Span::styled(std::mem::take(&mut text), prev));
            }
            style = Some(s);
        }
        text.push(c);
    }
    if let Some(prev) = style {
        spans.push(Span::styled(text, prev));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn first() -> Span<'static> {
        Span::styled("◆ ", Style::default())
    }

    #[test]
    fn heading_is_bold_and_has_no_hashes() {
        let lines = render("# Title", 40, first());
        assert_eq!(text_of(&lines), vec!["◆ Title"]);
        let title = &lines[0].spans[1];
        assert!(title.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn inline_code_and_bold() {
        let lines = render("use `cargo` and **bold** here", 60, first());
        assert_eq!(text_of(&lines), vec!["◆ use cargo and bold here"]);
        let spans = &lines[0].spans;
        assert!(spans
            .iter()
            .any(|s| s.content == "cargo" && s.style.fg == Some(Color::Yellow)));
        assert!(spans
            .iter()
            .any(|s| s.content == "bold" && s.style.add_modifier.contains(Modifier::BOLD)));
    }

    #[test]
    fn unmatched_markers_stay_as_text() {
        let lines = render("a ** b ` c", 60, first());
        assert_eq!(text_of(&lines), vec!["◆ a ** b ` c"]);
    }

    #[test]
    fn fenced_code_is_not_wrapped_and_is_clipped() {
        let text = "before\n```rust\nlet a = 1; let b = 2; let c = 3;\n```\nafter";
        let lines = render(text, 16, first());
        let rows = text_of(&lines);
        assert_eq!(rows[0], "◆ before");
        assert_eq!(rows[1], "  let a = 1; let"); // clipped at 16 cells, no wrap
        assert_eq!(rows[2], "  after");
        assert!(lines[1].spans.iter().any(|s| s.style.bg.is_some()));
    }

    #[test]
    fn lists_hang_under_their_text() {
        let text = "- alpha beta gamma delta\n1. first item of the list";
        let rows = text_of(&render(text, 14, first()));
        assert_eq!(rows[0], "◆ • alpha beta");
        assert_eq!(rows[1], "    gamma");
        assert_eq!(rows[2], "    delta");
        assert_eq!(rows[3], "  1. first");
        assert!(
            rows[4].starts_with("     "),
            "continuation rows hang: {rows:?}"
        );
    }

    #[test]
    fn quotes_are_dim() {
        let lines = render("> quoted words", 40, first());
        assert_eq!(text_of(&lines), vec!["◆ │ quoted words"]);
        assert!(lines[0]
            .spans
            .iter()
            .any(|s| s.style.add_modifier.contains(Modifier::DIM)));
    }

    #[test]
    fn plain_keeps_markup_and_wraps_words() {
        let rows = text_of(&plain("**not bold** here", 16, Span::raw("you › ")));
        assert_eq!(rows[0], "you › **not");
        assert_eq!(rows[1], "      bold**");
        assert!(
            rows.iter().any(|r| r.contains("**")),
            "markup stays literal: {rows:?}"
        );
    }

    #[test]
    fn empty_text_gives_the_prefix_alone() {
        assert_eq!(text_of(&render("", 20, first())), vec!["◆ "]);
    }
}

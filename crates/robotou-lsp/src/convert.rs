//! Conversions between the editor's positions (line, char column) and the protocol's (line,
//! UTF-16 or UTF-8 offset), file paths and `file:` URIs, and markdown hover text to plain text.
//! Everything that needs line text takes the document text, so the conversions are tested without
//! a server.

use std::path::{Path, PathBuf};

use lsp_types::{MarkedString, MarkupKind};
use robotou_core::{LspPos, LspRange};

/// How a server counts columns. The protocol default is UTF-16.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    /// Columns are UTF-16 code units.
    Utf16,
    /// Columns are UTF-8 bytes.
    Utf8,
}

impl Encoding {
    /// The encoding a server picked from `positionEncodings` (or `positionEncoding` in the result).
    /// Unknown names give `None`, which means UTF-16.
    pub fn from_server(name: &str) -> Option<Encoding> {
        match name {
            "utf-16" => Some(Encoding::Utf16),
            "utf-8" => Some(Encoding::Utf8),
            _ => None,
        }
    }

    /// The name sent in `general.positionEncodings`.
    pub fn wire_name(self) -> &'static str {
        match self {
            Encoding::Utf16 => "utf-16",
            Encoding::Utf8 => "utf-8",
        }
    }

    fn width(self, ch: char) -> u32 {
        match self {
            Encoding::Utf16 => ch.len_utf16() as u32,
            Encoding::Utf8 => ch.len_utf8() as u32,
        }
    }
}

/// Protocol offset of char column `col` in `line`.
///
/// A column past the end of the line maps to the end of the line, which is where servers
/// expect to find it.
pub fn char_to_wire(line: &str, col: u32, enc: Encoding) -> u32 {
    let mut wire = 0;
    for (index, ch) in line.chars().enumerate() {
        if index as u32 == col {
            return wire;
        }
        wire += enc.width(ch);
    }
    wire
}

/// Char column of protocol offset `wire` in `line`.
///
/// An offset inside a character (half a surrogate pair, or inside a UTF-8 sequence) maps to that
/// character. An offset past the end maps to the char count.
pub fn wire_to_char(line: &str, wire: u32, enc: Encoding) -> u32 {
    let mut acc = 0;
    for (index, ch) in line.chars().enumerate() {
        if acc >= wire {
            return index as u32;
        }
        acc += enc.width(ch);
        if acc > wire {
            return index as u32;
        }
    }
    line.chars().count() as u32
}

/// The text of line `index` without its line terminator. Lines past the end are empty.
pub fn line_text(text: &str, index: u32) -> &str {
    let mut rest = text;
    for _ in 0..index {
        match rest.find('\n') {
            Some(end) => rest = &rest[end + 1..],
            None => return "",
        }
    }
    let line = rest.find('\n').map_or(rest, |end| &rest[..end]);
    line.strip_suffix('\r').unwrap_or(line)
}

/// Number of lines in the text. An empty text has one line; a trailing newline starts another.
pub fn line_count(text: &str) -> u32 {
    text.matches('\n').count() as u32 + 1
}

/// Byte offset of an editor position in `text`. Clamps to the end of the line and of the text.
pub fn pos_to_byte(text: &str, pos: LspPos) -> usize {
    let mut line_start = 0;
    for _ in 0..pos.line {
        match text[line_start..].find('\n') {
            Some(end) => line_start += end + 1,
            None => return text.len(),
        }
    }
    let line = line_text(text, pos.line);
    let within = line
        .char_indices()
        .nth(pos.col as usize)
        .map_or(line.len(), |(byte, _)| byte);
    line_start + within
}

/// Converts a protocol position in `text` to an editor position.
pub fn wire_pos_to_char(text: &str, line: u32, wire_col: u32, enc: Encoding) -> LspPos {
    let col = wire_to_char(line_text(text, line), wire_col, enc);
    LspPos::new(line, col)
}

/// Converts an editor position in `text` to protocol `(line, column)`.
pub fn char_pos_to_wire(text: &str, pos: LspPos, enc: Encoding) -> (u32, u32) {
    let col = char_to_wire(line_text(text, pos.line), pos.col, enc);
    (pos.line, col)
}

/// Converts a protocol range (given as `(line, col)` pairs) in `text` to an editor range.
pub fn wire_range_to_char(
    text: &str,
    start: (u32, u32),
    end: (u32, u32),
    enc: Encoding,
) -> LspRange {
    LspRange::new(
        wire_pos_to_char(text, start.0, start.1, enc),
        wire_pos_to_char(text, end.0, end.1, enc),
    )
}

/// Applies one edit to `text`: replaces `range` (or the whole text when `None`) with `new`.
pub fn apply_change(text: &mut String, range: Option<LspRange>, new: &str) {
    match range {
        None => *text = new.to_string(),
        Some(range) => {
            let start = pos_to_byte(text, range.start);
            let end = pos_to_byte(text, range.end).max(start);
            text.replace_range(start..end, new);
        }
    }
}

/// The `file:` URI of an absolute path, as a string.
pub fn path_to_uri(path: &Path) -> Option<String> {
    url::Url::from_file_path(path)
        .ok()
        .map(|url| url.to_string())
}

/// The path of a `file:` URI. Other schemes and malformed URIs give `None`.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let url = url::Url::parse(uri).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    url.to_file_path().ok()
}

/// Turns a markdown document into plain text for the hover popup. Fenced code blocks lose their
/// fences and are indented by four spaces. Headings, emphasis, inline code and links lose their
/// markup. Runs of blank lines collapse to one.
pub fn markdown_to_plain(markdown: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_fence = false;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            out.push(format!("    {line}"));
            continue;
        }
        let heading = trimmed.trim_start_matches('#');
        let line = if heading.len() < trimmed.len() && heading.starts_with(' ') {
            heading.trim_start().to_string()
        } else {
            line.to_string()
        };
        out.push(strip_inline_markup(&line));
    }
    collapse_blank_lines(&out)
}

fn strip_inline_markup(line: &str) -> String {
    let no_links = strip_links(line);
    no_links
        .replace("**", "")
        .replace("__", "")
        .replace('`', "")
        .trim_end()
        .to_string()
}

/// Replaces `[text](target)` with `text`. Unmatched brackets are kept as they are.
fn strip_links(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let parsed = after.find("](").and_then(|mid| {
            let label = &after[..mid];
            let target_start = mid + 2;
            after[target_start..]
                .find(')')
                .map(|close| (label, target_start + close + 1))
        });
        match parsed {
            Some((label, consumed)) if !label.contains('[') => {
                out.push_str(&rest[..open]);
                out.push_str(label);
                rest = &after[consumed..];
            }
            _ => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Joins the lines, keeping their indentation. Runs of blank lines become one, and blank lines
/// at either end are dropped.
fn collapse_blank_lines(lines: &[String]) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for line in lines {
        let blank = line.trim().is_empty();
        if blank && kept.last().is_none_or(|last| last.is_empty()) {
            continue;
        }
        kept.push(if blank { "" } else { line.trim_end() });
    }
    while kept.last().is_some_and(|last| last.is_empty()) {
        kept.pop();
    }
    kept.join("\n")
}

/// Plain text of a `MarkedString`. Code is indented like code blocks in markdown.
pub fn marked_string_to_plain(item: &MarkedString) -> String {
    match item {
        MarkedString::String(text) => markdown_to_plain(text),
        MarkedString::LanguageString(code) => code
            .value
            .lines()
            .map(|line| format!("    {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Plain text of markup content: plaintext is kept as it is, markdown goes through
/// [`markdown_to_plain`].
pub fn markup_to_plain(kind: &MarkupKind, value: &str) -> String {
    if *kind == MarkupKind::PlainText {
        value.trim().to_string()
    } else {
        markdown_to_plain(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // "a😀b字c": chars a, 😀 (2 UTF-16 units, 4 bytes), b, 字 (1 unit, 3 bytes), c.
    const LINE: &str = "a😀b字c";

    #[test]
    fn char_to_utf16_counts_surrogate_pairs() {
        assert_eq!(char_to_wire(LINE, 0, Encoding::Utf16), 0);
        assert_eq!(char_to_wire(LINE, 1, Encoding::Utf16), 1);
        assert_eq!(char_to_wire(LINE, 2, Encoding::Utf16), 3);
        assert_eq!(char_to_wire(LINE, 3, Encoding::Utf16), 4);
        assert_eq!(char_to_wire(LINE, 4, Encoding::Utf16), 5);
    }

    #[test]
    fn char_to_utf8_counts_bytes() {
        assert_eq!(char_to_wire(LINE, 1, Encoding::Utf8), 1);
        assert_eq!(char_to_wire(LINE, 2, Encoding::Utf8), 5);
        assert_eq!(char_to_wire(LINE, 3, Encoding::Utf8), 6);
        assert_eq!(char_to_wire(LINE, 4, Encoding::Utf8), 9);
    }

    #[test]
    fn utf16_to_char_round_trips_and_floors_inside_pairs() {
        for col in 0..=5 {
            let wire = char_to_wire(LINE, col, Encoding::Utf16);
            assert_eq!(wire_to_char(LINE, wire, Encoding::Utf16), col);
        }
        // Offset 2 is the second half of the emoji: it belongs to the emoji's char.
        assert_eq!(wire_to_char(LINE, 2, Encoding::Utf16), 1);
        assert_eq!(wire_to_char(LINE, 3, Encoding::Utf16), 2);
    }

    #[test]
    fn utf8_to_char_floors_inside_multibyte_chars() {
        for col in 0..=5 {
            let wire = char_to_wire(LINE, col, Encoding::Utf8);
            assert_eq!(wire_to_char(LINE, wire, Encoding::Utf8), col);
        }
        assert_eq!(wire_to_char(LINE, 2, Encoding::Utf8), 1);
        assert_eq!(wire_to_char(LINE, 7, Encoding::Utf8), 3);
    }

    #[test]
    fn positions_past_the_end_clamp() {
        assert_eq!(char_to_wire(LINE, 99, Encoding::Utf16), 6);
        assert_eq!(char_to_wire(LINE, 99, Encoding::Utf8), 10);
        assert_eq!(wire_to_char(LINE, 99, Encoding::Utf16), 5);
        assert_eq!(wire_to_char(LINE, 99, Encoding::Utf8), 5);
        assert_eq!(wire_to_char("", 3, Encoding::Utf16), 0);
    }

    #[test]
    fn cjk_is_one_unit_utf16_and_three_bytes_utf8() {
        let line = "字字x";
        assert_eq!(char_to_wire(line, 1, Encoding::Utf16), 1);
        assert_eq!(char_to_wire(line, 2, Encoding::Utf8), 6);
        assert_eq!(wire_to_char(line, 4, Encoding::Utf8), 1);
        assert_eq!(wire_to_char(line, 2, Encoding::Utf16), 2);
    }

    #[test]
    fn line_text_handles_crlf_and_missing_lines() {
        let text = "one\r\ntwo\nthree";
        assert_eq!(line_text(text, 0), "one");
        assert_eq!(line_text(text, 1), "two");
        assert_eq!(line_text(text, 2), "three");
        assert_eq!(line_text(text, 3), "");
        assert_eq!(line_count(text), 3);
        assert_eq!(line_count(""), 1);
        assert_eq!(line_count("a\n"), 2);
    }

    #[test]
    fn wire_position_to_char_position_across_lines() {
        let text = "fn main() {}\nlet s = \"😀\";\n";
        // Protocol: line 1, after the emoji and the closing quote (UTF-16 col 11).
        let pos = wire_pos_to_char(text, 1, 11, Encoding::Utf16);
        assert_eq!(pos, LspPos::new(1, 10));
        assert_eq!(char_pos_to_wire(text, pos, Encoding::Utf16), (1, 11));
        assert_eq!(char_pos_to_wire(text, pos, Encoding::Utf8), (1, 13));
    }

    #[test]
    fn wire_range_to_char_range() {
        let text = "x = \"😀\"\n";
        let range = wire_range_to_char(text, (0, 4), (0, 8), Encoding::Utf16);
        assert_eq!(range.start, LspPos::new(0, 4));
        assert_eq!(range.end, LspPos::new(0, 7));
    }

    #[test]
    fn apply_change_incremental_and_full() {
        let mut text = String::from("let a = 1;\nlet b = 😀;\n");
        // Replace "1" on line 0 (chars 8..9).
        apply_change(
            &mut text,
            Some(LspRange::new(LspPos::new(0, 8), LspPos::new(0, 9))),
            "22",
        );
        assert_eq!(text, "let a = 22;\nlet b = 😀;\n");
        // Replace the emoji (char 8 on line 1) with "x".
        apply_change(
            &mut text,
            Some(LspRange::new(LspPos::new(1, 8), LspPos::new(1, 9))),
            "x",
        );
        assert_eq!(text, "let a = 22;\nlet b = x;\n");
        // Insert at end of text.
        apply_change(
            &mut text,
            Some(LspRange::new(LspPos::new(9, 0), LspPos::new(9, 0))),
            "end",
        );
        assert_eq!(text, "let a = 22;\nlet b = x;\nend");
        apply_change(&mut text, None, "fresh");
        assert_eq!(text, "fresh");
    }

    #[test]
    fn apply_change_with_inverted_range_does_not_panic() {
        let mut text = String::from("abc");
        apply_change(
            &mut text,
            Some(LspRange::new(LspPos::new(0, 2), LspPos::new(0, 1))),
            "Z",
        );
        assert_eq!(text, "abZc");
    }

    #[test]
    fn server_encoding_names() {
        assert_eq!(Encoding::from_server("utf-8"), Some(Encoding::Utf8));
        assert_eq!(Encoding::from_server("utf-16"), Some(Encoding::Utf16));
        assert_eq!(Encoding::from_server("utf-32"), None);
        assert_eq!(Encoding::Utf8.wire_name(), "utf-8");
    }

    #[test]
    fn file_paths_and_uris() {
        let dir = std::env::temp_dir();
        let path = dir.join("robotou test").join("main.rs");
        let uri = path_to_uri(&path).expect("absolute path converts");
        assert!(uri.starts_with("file://"), "{uri}");
        assert!(uri.contains("robotou%20test"), "{uri}");
        assert_eq!(uri_to_path(&uri), Some(path));
        assert_eq!(uri_to_path("https://example.com/x"), None);
        assert_eq!(uri_to_path("not a uri"), None);
        assert_eq!(path_to_uri(Path::new("relative/x.rs")), None);
    }

    #[test]
    fn hover_markdown_becomes_plain_text() {
        let md = "# Title\n\n```rust\nfn f() -> u8\n```\n\nSee [the docs](https://x.y) and `code` **bold**.\n\n\n\nEnd";
        let plain = markdown_to_plain(md);
        assert_eq!(
            plain,
            "Title\n\n    fn f() -> u8\n\nSee the docs and code bold.\n\nEnd"
        );
    }

    #[test]
    fn unmatched_brackets_are_kept() {
        assert_eq!(markdown_to_plain("a [b c"), "a [b c");
        assert_eq!(markdown_to_plain("[x] y"), "[x] y");
    }

    #[test]
    fn marked_strings_and_markup() {
        let code = MarkedString::LanguageString(lsp_types::LanguageString {
            language: "python".into(),
            value: "def f():\n    pass".into(),
        });
        assert_eq!(marked_string_to_plain(&code), "    def f():\n        pass");
        assert_eq!(
            marked_string_to_plain(&MarkedString::String("**hi**".into())),
            "hi"
        );
        assert_eq!(
            markup_to_plain(&MarkupKind::PlainText, " raw **x** "),
            "raw **x**"
        );
        assert_eq!(markup_to_plain(&MarkupKind::Markdown, "**x**"), "x");
    }
}

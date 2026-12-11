//! Bounded Markdown-to-HTML rendering for the isolated content origin.
//!
//! This is a deliberately small CommonMark subset because no reviewed Markdown crate is available
//! in the offline dependency set. It supports ATX headings, paragraphs, emphasis, code spans and
//! fenced blocks, links/images, block quotes, ordered/unordered lists, and pipe tables. Raw HTML is
//! passed through unchanged and is therefore suitable only for the sandboxed content origin.

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const DEFAULT_MARKDOWN_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_RENDER_DEBOUNCE: Duration = Duration::from_millis(180);
const MAX_BLOCKQUOTE_DEPTH: usize = 32;
const WORK_PER_INPUT_BYTE: usize = 24;
const OUTPUT_PER_INPUT_BYTE: usize = 8;

#[derive(Clone, Debug, Default)]
pub struct ReferenceMap {
    rewritten: HashMap<String, String>,
}

impl ReferenceMap {
    pub fn insert(&mut self, original: impl Into<String>, rewritten: impl Into<String>) {
        self.rewritten.insert(original.into(), rewritten.into());
    }

    pub fn resolve<'a>(&'a self, reference: &'a str) -> &'a str {
        self.rewritten
            .get(reference)
            .map_or(reference, String::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderError {
    TooLarge { maximum: usize },
    NestingLimit { maximum: usize },
    WorkLimit,
    OutputLimit,
}

struct RenderBudget {
    work_left: usize,
    output_limit: usize,
}

impl RenderBudget {
    fn charge(&mut self, amount: usize) -> Result<(), RenderError> {
        self.work_left = self
            .work_left
            .checked_sub(amount)
            .ok_or(RenderError::WorkLimit)?;
        Ok(())
    }

    fn check_output(&self, output: &str) -> Result<(), RenderError> {
        (output.len() <= self.output_limit)
            .then_some(())
            .ok_or(RenderError::OutputLimit)
    }
}

pub fn render_markdown(source: &str, references: &ReferenceMap) -> Result<String, RenderError> {
    render_markdown_bounded(source, references, DEFAULT_MARKDOWN_BYTES)
}

pub fn render_markdown_bounded(
    source: &str,
    references: &ReferenceMap,
    maximum_bytes: usize,
) -> Result<String, RenderError> {
    if source.len() > maximum_bytes {
        return Err(RenderError::TooLarge {
            maximum: maximum_bytes,
        });
    }
    let mut budget = RenderBudget {
        work_left: source.len().saturating_mul(WORK_PER_INPUT_BYTE).max(1_024),
        output_limit: source
            .len()
            .saturating_mul(OUTPUT_PER_INPUT_BYTE)
            .saturating_add(1_024),
    };
    render_markdown_inner(source, references, 0, &mut budget)
}

fn render_markdown_inner(
    source: &str,
    references: &ReferenceMap,
    depth: usize,
    budget: &mut RenderBudget,
) -> Result<String, RenderError> {
    if depth > MAX_BLOCKQUOTE_DEPTH {
        return Err(RenderError::NestingLimit {
            maximum: MAX_BLOCKQUOTE_DEPTH,
        });
    }
    budget.charge(source.len())?;
    let lines: Vec<&str> = source.lines().collect();
    let mut output = String::with_capacity(source.len().saturating_add(source.len() / 4));
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() {
            index += 1;
            continue;
        }
        if let Some(fence) = fence_start(line) {
            let language = fence.1;
            index += 1;
            let mut code = String::new();
            while index < lines.len() && !lines[index].trim_start().starts_with(fence.0) {
                if !code.is_empty() {
                    code.push('\n');
                }
                code.push_str(lines[index]);
                index += 1;
            }
            if index < lines.len() {
                index += 1;
            }
            output.push_str("<pre><code");
            if !language.is_empty()
                && language
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            {
                output.push_str(" class=\"language-");
                output.push_str(language);
                output.push('"');
            }
            output.push('>');
            escape_html_into(&code, &mut output);
            output.push_str("</code></pre>\n");
            continue;
        }
        if let Some((level, text)) = heading(line) {
            output.push_str(&format!("<h{level}>"));
            inline(text, references, &mut output, budget, 0)?;
            output.push_str(&format!("</h{level}>\n"));
            index += 1;
            continue;
        }
        if is_table_header(&lines, index) {
            let headers = split_table_row(lines[index]);
            let aligns = table_alignments(lines[index + 1]);
            index += 2;
            output.push_str("<table><thead><tr>");
            for (cell, align) in headers.iter().zip(aligns.iter()) {
                output.push_str("<th");
                alignment_attribute(align, &mut output);
                output.push('>');
                inline(cell, references, &mut output, budget, 0)?;
                output.push_str("</th>");
            }
            output.push_str("</tr></thead><tbody>");
            while index < lines.len()
                && lines[index].contains('|')
                && !lines[index].trim().is_empty()
            {
                output.push_str("<tr>");
                for (column, cell) in split_table_row(lines[index]).iter().enumerate() {
                    output.push_str("<td");
                    if let Some(align) = aligns.get(column) {
                        alignment_attribute(align, &mut output);
                    }
                    output.push('>');
                    inline(cell, references, &mut output, budget, 0)?;
                    output.push_str("</td>");
                }
                output.push_str("</tr>");
                index += 1;
            }
            output.push_str("</tbody></table>\n");
            continue;
        }
        if unordered_item(line).is_some() {
            output.push_str("<ul>");
            while index < lines.len() {
                let Some(item) = unordered_item(lines[index]) else {
                    break;
                };
                output.push_str("<li>");
                inline(item, references, &mut output, budget, 0)?;
                output.push_str("</li>");
                index += 1;
            }
            output.push_str("</ul>\n");
            continue;
        }
        if ordered_item(line).is_some() {
            output.push_str("<ol>");
            while index < lines.len() {
                let Some(item) = ordered_item(lines[index]) else {
                    break;
                };
                output.push_str("<li>");
                inline(item, references, &mut output, budget, 0)?;
                output.push_str("</li>");
                index += 1;
            }
            output.push_str("</ol>\n");
            continue;
        }
        if line.trim_start().starts_with('>') {
            let mut quoted = String::new();
            while index < lines.len() && lines[index].trim_start().starts_with('>') {
                if !quoted.is_empty() {
                    quoted.push('\n');
                }
                quoted.push_str(
                    lines[index].trim_start()[1..]
                        .strip_prefix(' ')
                        .unwrap_or(&lines[index].trim_start()[1..]),
                );
                index += 1;
            }
            output.push_str("<blockquote>");
            output.push_str(&render_markdown_inner(
                &quoted,
                references,
                depth + 1,
                budget,
            )?);
            output.push_str("</blockquote>\n");
            continue;
        }
        if line.trim_start().starts_with('<') {
            while index < lines.len() && !lines[index].trim().is_empty() {
                output.push_str(lines[index]);
                output.push('\n');
                index += 1;
            }
            continue;
        }
        let mut paragraph = String::new();
        while index < lines.len()
            && !lines[index].trim().is_empty()
            && heading(lines[index]).is_none()
            && fence_start(lines[index]).is_none()
            && unordered_item(lines[index]).is_none()
            && ordered_item(lines[index]).is_none()
            && !lines[index].trim_start().starts_with('>')
            && !is_table_header(&lines, index)
        {
            if !paragraph.is_empty() {
                paragraph.push(' ');
            }
            paragraph.push_str(lines[index].trim());
            index += 1;
        }
        output.push_str("<p>");
        inline(&paragraph, references, &mut output, budget, 0)?;
        output.push_str("</p>\n");
        budget.check_output(&output)?;
    }
    budget.check_output(&output)?;
    Ok(output)
}

fn fence_start(line: &str) -> Option<(&'static str, &str)> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("```") {
        Some(("```", rest.trim()))
    } else if let Some(rest) = trimmed.strip_prefix("~~~") {
        Some(("~~~", rest.trim()))
    } else {
        None
    }
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();
    let count = trimmed.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&count) || trimmed.as_bytes().get(count) != Some(&b' ') {
        return None;
    }
    Some((count, trimmed[count + 1..].trim_end_matches('#').trim_end()))
}

fn unordered_item(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    ["- ", "* ", "+ "]
        .iter()
        .find_map(|prefix| trimmed.strip_prefix(prefix))
}

fn ordered_item(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || trimmed.as_bytes().get(digits..digits + 2) != Some(b". ") {
        return None;
    }
    Some(&trimmed[digits + 2..])
}

fn is_table_header(lines: &[&str], index: usize) -> bool {
    index + 1 < lines.len()
        && lines[index].contains('|')
        && !table_alignments(lines[index + 1]).is_empty()
        && split_table_row(lines[index]).len() == table_alignments(lines[index + 1]).len()
}

#[derive(Clone, Copy)]
enum Alignment {
    None,
    Left,
    Center,
    Right,
}

fn table_alignments(line: &str) -> Vec<Alignment> {
    let cells = split_table_row(line);
    if cells.is_empty() {
        return Vec::new();
    }
    cells
        .into_iter()
        .map(|cell| {
            let cell = cell.trim();
            let left = cell.starts_with(':');
            let right = cell.ends_with(':');
            let core = cell.trim_matches(':');
            if core.len() < 3 || !core.bytes().all(|byte| byte == b'-') {
                return None;
            }
            Some(match (left, right) {
                (true, true) => Alignment::Center,
                (true, false) => Alignment::Left,
                (false, true) => Alignment::Right,
                _ => Alignment::None,
            })
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

fn split_table_row(line: &str) -> Vec<&str> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .collect()
}

fn alignment_attribute(alignment: &Alignment, output: &mut String) {
    let value = match alignment {
        Alignment::None => return,
        Alignment::Left => "left",
        Alignment::Center => "center",
        Alignment::Right => "right",
    };
    output.push_str(" style=\"text-align:");
    output.push_str(value);
    output.push('"');
}

fn inline(
    source: &str,
    references: &ReferenceMap,
    output: &mut String,
    budget: &mut RenderBudget,
    depth: usize,
) -> Result<(), RenderError> {
    if depth > MAX_BLOCKQUOTE_DEPTH {
        return Err(RenderError::NestingLimit {
            maximum: MAX_BLOCKQUOTE_DEPTH,
        });
    }
    budget.charge(source.len())?;
    let bytes = source.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            if let Some(end) = find_bounded(&source[index + 1..], "`", budget)? {
                output.push_str("<code>");
                escape_html_into(&source[index + 1..index + 1 + end], output);
                output.push_str("</code>");
                index += end + 2;
                continue;
            }
        }
        if source[index..].starts_with("**") || source[index..].starts_with("__") {
            let delimiter = &source[index..index + 2];
            if let Some(end) = find_bounded(&source[index + 2..], delimiter, budget)? {
                output.push_str("<strong>");
                inline(
                    &source[index + 2..index + 2 + end],
                    references,
                    output,
                    budget,
                    depth + 1,
                )?;
                output.push_str("</strong>");
                index += end + 4;
                continue;
            }
        }
        if matches!(bytes[index], b'*' | b'_') {
            let delimiter = bytes[index] as char;
            let delimiter = delimiter.to_string();
            if let Some(end) = find_bounded(&source[index + 1..], &delimiter, budget)? {
                output.push_str("<em>");
                inline(
                    &source[index + 1..index + 1 + end],
                    references,
                    output,
                    budget,
                    depth + 1,
                )?;
                output.push_str("</em>");
                index += end + 2;
                continue;
            }
        }
        let image = bytes[index] == b'!' && bytes.get(index + 1) == Some(&b'[');
        let link = bytes[index] == b'[';
        if image || link {
            let label_start = index + usize::from(image) + 1;
            if let Some(label_end_offset) = find_bounded(&source[label_start..], "](", budget)? {
                let label_end = label_start + label_end_offset;
                let target_start = label_end + 2;
                if let Some(target_end_offset) = find_bounded(&source[target_start..], ")", budget)?
                {
                    let target_end = target_start + target_end_offset;
                    let raw_target = source[target_start..target_end].trim();
                    let target = markdown_destination(raw_target);
                    let resolved = references.resolve(target);
                    if image {
                        output.push_str("<img src=\"");
                        escape_attribute_into(resolved, output);
                        output.push_str("\" alt=\"");
                        escape_attribute_into(&source[label_start..label_end], output);
                        output.push_str("\">");
                    } else {
                        output.push_str("<a href=\"");
                        escape_attribute_into(resolved, output);
                        output.push_str("\" rel=\"noreferrer noopener\">");
                        inline(
                            &source[label_start..label_end],
                            references,
                            output,
                            budget,
                            depth + 1,
                        )?;
                        output.push_str("</a>");
                    }
                    index = target_end + 1;
                    continue;
                }
            }
        }
        if bytes[index] == b'<' {
            if let Some(end) = find_bounded(&source[index..], ">", budget)? {
                let candidate = &source[index..=index + end];
                if candidate.starts_with("</")
                    || candidate
                        .as_bytes()
                        .get(1)
                        .is_some_and(u8::is_ascii_alphabetic)
                {
                    output.push_str(candidate);
                    index += end + 1;
                    continue;
                }
            }
        }
        let ch = source[index..].chars().next().expect("character boundary");
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            _ => output.push(ch),
        }
        index += ch.len_utf8();
        budget.check_output(output)?;
    }
    Ok(())
}

pub(crate) fn markdown_destination(target: &str) -> &str {
    let target = target.trim();
    if target.starts_with('<') && target.ends_with('>') {
        return &target[1..target.len() - 1];
    }
    for (index, ch) in target.char_indices() {
        if !ch.is_whitespace() {
            continue;
        }
        let title = target[index..].trim_start();
        if matches!(title.as_bytes().first(), Some(b'\'' | b'"'))
            && title.as_bytes().last() == title.as_bytes().first()
        {
            return target[..index].trim_end();
        }
    }
    target
}

/// Returns link/image destinations from rendered Markdown syntax, skipping fenced and inline-code
/// examples. The boolean is true for images.
pub(crate) fn reference_destinations(source: &str) -> Vec<(String, bool)> {
    let mut result = Vec::new();
    let mut fenced: Option<&str> = None;
    for line in source.lines() {
        if let Some(marker) = fence_start(line).map(|value| value.0) {
            if fenced == Some(marker) {
                fenced = None;
            } else if fenced.is_none() {
                fenced = Some(marker);
            }
            continue;
        }
        if fenced.is_some() {
            continue;
        }
        let bytes = line.as_bytes();
        let mut index = 0;
        let mut code_delimiter = 0;
        while index < bytes.len() {
            if bytes[index] == b'`' {
                let count = bytes[index..]
                    .iter()
                    .take_while(|byte| **byte == b'`')
                    .count();
                if code_delimiter == 0 {
                    code_delimiter = count;
                } else if code_delimiter == count {
                    code_delimiter = 0;
                }
                index += count;
                continue;
            }
            if code_delimiter != 0 {
                index += 1;
                continue;
            }
            let image = bytes[index] == b'!' && bytes.get(index + 1) == Some(&b'[');
            let link = bytes[index] == b'[';
            if image || link {
                let label = index + usize::from(image) + 1;
                let Some(close_label) = line[label..].find("](") else {
                    break;
                };
                let start = label + close_label + 2;
                let Some(end) = line[start..].find(')') else {
                    break;
                };
                let destination = markdown_destination(&line[start..start + end]);
                if !destination.is_empty() {
                    result.push((destination.to_owned(), image));
                }
                index = start + end + 1;
                continue;
            }
            index += 1;
        }
    }
    result
}

pub(crate) fn raw_html_reference_source(source: &str) -> String {
    let mut output = String::with_capacity(source.len());
    let mut fenced: Option<&str> = None;
    for line in source.split_inclusive('\n') {
        let without_newline = line.strip_suffix('\n').unwrap_or(line);
        if let Some(marker) = fence_start(without_newline).map(|value| value.0) {
            if fenced == Some(marker) {
                fenced = None;
            } else if fenced.is_none() {
                fenced = Some(marker);
            }
            output.extend(std::iter::repeat_n(' ', without_newline.len()));
        } else if fenced.is_some() {
            output.extend(std::iter::repeat_n(' ', without_newline.len()));
        } else {
            let bytes = without_newline.as_bytes();
            let mut index = 0;
            let mut delimiter = 0;
            while index < bytes.len() {
                if bytes[index] == b'`' {
                    let count = bytes[index..]
                        .iter()
                        .take_while(|byte| **byte == b'`')
                        .count();
                    if delimiter == 0 {
                        delimiter = count;
                    } else if delimiter == count {
                        delimiter = 0;
                    }
                    output.extend(std::iter::repeat_n(' ', count));
                    index += count;
                } else {
                    let ch = without_newline[index..]
                        .chars()
                        .next()
                        .expect("character boundary");
                    if delimiter == 0 {
                        output.push(ch);
                    } else {
                        output.extend(std::iter::repeat_n(' ', ch.len_utf8()));
                    }
                    index += ch.len_utf8();
                }
            }
        }
        if line.ends_with('\n') {
            output.push('\n');
        }
    }
    output
}

pub(crate) fn image_destinations(source: &str) -> Vec<String> {
    reference_destinations(source)
        .into_iter()
        .filter_map(|(destination, image)| image.then_some(destination))
        .collect()
}

fn find_bounded(
    haystack: &str,
    needle: &str,
    budget: &mut RenderBudget,
) -> Result<Option<usize>, RenderError> {
    budget.charge(haystack.len())?;
    Ok(haystack.find(needle))
}

fn escape_html_into(source: &str, output: &mut String) {
    for ch in source.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            _ => output.push(ch),
        }
    }
}

fn escape_attribute_into(source: &str, output: &mut String) {
    escape_html_into(source, output);
}

#[derive(Clone, Debug)]
struct PendingRender {
    epoch: u64,
    source: String,
    ready_at: Instant,
}

/// Keeps only the newest submitted epoch. It has no filesystem handle and cannot save a source.
pub struct MarkdownRenderQueue {
    maximum_bytes: usize,
    debounce: Duration,
    newest_epoch: Option<u64>,
    pending: Option<PendingRender>,
}

impl MarkdownRenderQueue {
    pub fn new(maximum_bytes: usize, debounce: Duration) -> Self {
        Self {
            maximum_bytes,
            debounce,
            newest_epoch: None,
            pending: None,
        }
    }

    pub fn standard() -> Self {
        Self::new(DEFAULT_MARKDOWN_BYTES, DEFAULT_RENDER_DEBOUNCE)
    }

    pub fn submit(
        &mut self,
        epoch: u64,
        source: String,
        now: Instant,
    ) -> Result<bool, RenderError> {
        if source.len() > self.maximum_bytes {
            return Err(RenderError::TooLarge {
                maximum: self.maximum_bytes,
            });
        }
        if self.newest_epoch.is_some_and(|newest| epoch < newest) {
            return Ok(false);
        }
        self.newest_epoch = Some(epoch);
        self.pending = Some(PendingRender {
            epoch,
            source,
            ready_at: now + self.debounce,
        });
        Ok(true)
    }

    pub fn take_ready(
        &mut self,
        now: Instant,
        references: &ReferenceMap,
    ) -> Result<Option<(u64, String)>, RenderError> {
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| now < pending.ready_at)
        {
            return Ok(None);
        }
        let pending = self.pending.take().expect("ready pending render");
        if self.newest_epoch != Some(pending.epoch) {
            return Ok(None);
        }
        let html = render_markdown_bounded(&pending.source, references, self.maximum_bytes)?;
        Ok(Some((pending.epoch, html)))
    }
}

impl Default for MarkdownRenderQueue {
    fn default() -> Self {
        Self::standard()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixtures_cover_common_subset_non_ascii_and_relative_images() {
        let mut refs = ReferenceMap::default();
        refs.insert("图 片.png", "/content/doc/asset");
        let markdown = r#"# 标题

Paragraph with *emphasis*, **strong**, `code`, [link](https://example.test), and ![替代](图 片.png).

- one
- two

1. first
2. second

> quoted

| Name | Value |
| :--- | ---: |
| 日本語 | 2 |

```rust
fn main() { println!("<x>"); }
```
"#;
        let html = render_markdown(markdown, &refs).unwrap();
        for expected in [
            "<h1>标题</h1>",
            "<em>emphasis</em>",
            "<strong>strong</strong>",
            "<code>code</code>",
            "<ul><li>one</li><li>two</li></ul>",
            "<ol><li>first</li><li>second</li></ol>",
            "<blockquote><p>quoted</p>",
            "<table>",
            "日本語",
            "src=\"/content/doc/asset\"",
            "&lt;x&gt;",
        ] {
            assert!(html.contains(expected), "missing {expected}: {html}");
        }
    }

    #[test]
    fn pathological_nesting_and_unmatched_delimiters_are_bounded() {
        let nested = format!("{}text", "> ".repeat(MAX_BLOCKQUOTE_DEPTH + 2));
        assert!(matches!(
            render_markdown(&nested, &ReferenceMap::default()),
            Err(RenderError::NestingLimit { .. }) | Err(RenderError::WorkLimit)
        ));

        let unmatched = "[".repeat(200_000);
        assert_eq!(
            render_markdown(&unmatched, &ReferenceMap::default()),
            Err(RenderError::WorkLimit)
        );
    }

    #[test]
    fn titled_image_uses_only_the_destination_for_rewrite() {
        let mut refs = ReferenceMap::default();
        refs.insert("image.png", "/content/doc/image");
        let html = render_markdown("![alt](image.png \"title\")", &refs).unwrap();
        assert!(html.contains("src=\"/content/doc/image\""), "{html}");
    }

    #[test]
    fn discovery_skips_inline_examples_and_keeps_multiword_titles_out_of_destinations() {
        assert_eq!(
            reference_destinations(
                "`![example](secret.png)` ![real](image.png \"a multi word title\") [doc](guide.html 'read this')"
            ),
            vec![("image.png".into(), true), ("guide.html".into(), false)]
        );
        let source = raw_html_reference_source(
            "`<img src='inline.png'>`\n```html\n<img src='fenced.png'>\n```\n<img src='real.png'>",
        );
        assert!(!source.contains("inline.png"));
        assert!(!source.contains("fenced.png"));
        assert!(source.contains("real.png"));
    }

    #[test]
    fn incomplete_reference_discovery_is_linear_and_bounded() {
        let source = "[".repeat(1_000_000);
        let started = std::time::Instant::now();
        assert!(reference_destinations(&source).is_empty());
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn raw_html_is_passed_only_as_untrusted_render_output() {
        let html = render_markdown(
            "<script>window.raw = true</script>\n\ntext <b>bold</b>",
            &ReferenceMap::default(),
        )
        .unwrap();
        assert!(html.contains("<script>window.raw = true</script>"));
        assert!(html.contains("<b>bold</b>"));
        // The renderer returns bytes only. Its type has no write/save operation.
    }

    #[test]
    fn newest_epoch_only_debounce_and_size_limits() {
        let now = Instant::now();
        let mut queue = MarkdownRenderQueue::new(8, Duration::from_millis(100));
        assert!(queue.submit(1, "old".into(), now).unwrap());
        assert!(queue
            .submit(2, "new".into(), now + Duration::from_millis(20))
            .unwrap());
        assert!(!queue
            .submit(1, "stale".into(), now + Duration::from_millis(30))
            .unwrap());
        assert_eq!(
            queue
                .take_ready(now + Duration::from_millis(119), &ReferenceMap::default())
                .unwrap(),
            None
        );
        let (epoch, html) = queue
            .take_ready(now + Duration::from_millis(120), &ReferenceMap::default())
            .unwrap()
            .unwrap();
        assert_eq!(epoch, 2);
        assert_eq!(html, "<p>new</p>\n");
        assert_eq!(
            queue
                .take_ready(now + Duration::from_secs(1), &ReferenceMap::default())
                .unwrap(),
            None
        );
        assert_eq!(
            queue.submit(3, "too large".into(), now),
            Err(RenderError::TooLarge { maximum: 8 })
        );
    }
}

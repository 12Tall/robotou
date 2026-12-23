//! Desktop preview only. The web file service has a separate markup policy.
use base64::{engine::general_purpose::STANDARD, Engine};
use pulldown_cmark::{html, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use robotou_editor::highlight::{highlight, Language};
use std::fmt::{self, Write};

#[derive(Default)]
struct Document(String);
impl Write for Document {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if self.0.len() + text.len() > super::FILE_LIMIT as usize {
            return Err(fmt::Error);
        }
        self.0.push_str(text);
        Ok(())
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn formula(tex: &str, block: bool) -> String {
    use latex2mathml::{latex_to_mathml, DisplayStyle};
    let style = if block {
        DisplayStyle::Block
    } else {
        DisplayStyle::Inline
    };
    if tex.len() <= 4096 && tex.matches(['{', '^', '_', '\\']).count() <= 128 {
        if let Ok(Ok(math)) = std::panic::catch_unwind(|| latex_to_mathml(tex, style)) {
            return math.replacen("<math ", &format!(r#"<math alttext="{}" "#, escape(tex)), 1);
        }
    }
    format!("<code>{}</code>", escape(tex))
}

// Require a diagram declaration. The renderer also accepts bare lines that
// resemble arrows, which can silently turn a typo into an unrelated graph.
fn diagram(text: &str) -> Option<String> {
    use mermaid_rs_renderer::{
        compute_layout, parse_mermaid_strict, render_svg, RenderOptions, Theme,
    };
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("%%"));
    let mut header = lines.next()?;
    if header == "---" {
        lines.find(|s| *s == "---")?;
        header = lines.next()?;
    }
    let kind = header
        .split([' ', '\t', ';', '-'])
        .next()?
        .to_ascii_lowercase();
    if !matches!(
        kind.as_str(),
        "graph"
            | "flowchart"
            | "sequencediagram"
            | "classdiagram"
            | "statediagram"
            | "erdiagram"
            | "pie"
            | "mindmap"
            | "journey"
            | "timeline"
            | "gantt"
            | "requirementdiagram"
            | "gitgraph"
            | "c4context"
            | "c4container"
            | "c4component"
            | "c4dynamic"
            | "c4deployment"
            | "sankey"
            | "quadrantchart"
            | "zenuml"
            | "block"
            | "packet"
            | "kanban"
            | "architecture"
            | "radar"
            | "treemap"
            | "xychart"
    ) {
        return None;
    }
    let graph = parse_mermaid_strict(text).ok()?.graph;
    if graph.nodes.len() > 160 || graph.edges.len() > 320 {
        return None;
    }
    let options = RenderOptions {
        theme: Theme {
            background: "#10161f".into(),
            primary_color: "#1b2736".into(),
            primary_text_color: "#dbe6f3".into(),
            primary_border_color: "#72ccdc".into(),
            line_color: "#86caff".into(),
            edge_label_background: "#10161f".into(),
            text_color: "#dbe6f3".into(),
            ..Theme::dark()
        },
        ..RenderOptions::default()
    };
    let layout = compute_layout(&graph, &options.theme, &options.layout);
    Some(render_svg(&layout, &options.theme, &options.layout))
}

fn code(info: &str, text: &str, diagrams: &mut usize) -> String {
    let lang = info
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if lang == "mermaid" && *diagrams > 0 && text.len() <= 8192 && text.lines().count() <= 160 {
        *diagrams -= 1;
        if let Ok(Some(svg)) = std::panic::catch_unwind(|| diagram(text)) {
            if svg.len() <= 1024 * 1024 {
                return format!(
                    r#"<img class="mermaid" alt="Mermaid" src="data:image/svg+xml;base64,{}">"#,
                    STANDARD.encode(svg)
                );
            }
        }
    }
    let ext = match lang.as_str() {
        "rust" => "rs",
        "python" | "python3" => "py",
        "javascript" => "js",
        "typescript" => "ts",
        "c++" => "cpp",
        "bash" | "shell" => "sh",
        "ruby" => "rb",
        other => other,
    };
    let mut result = String::from("<pre><code>");
    let mut pos = 0;
    if let Some(language) = Language::from_extension(ext).filter(|_| text.len() <= 65536) {
        for (range, token) in highlight(language, text) {
            if range.start < pos {
                continue;
            }
            result.push_str(&escape(&text[pos..range.start]));
            let class = token.split('.').next().unwrap_or_default();
            let _ = write!(
                result,
                "<span class=\"{}\">{}</span>",
                class,
                escape(&text[range.clone()])
            );
            pos = range.end;
        }
    }
    result.push_str(&escape(&text[pos..]));
    result.push_str("</code></pre>\n");
    result
}

pub(super) fn render(source: &str) -> Result<String, fmt::Error> {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_MATH
        | Options::ENABLE_GFM
        | Options::ENABLE_DEFINITION_LIST;
    let mut parser = Parser::new_ext(source, options);
    let mut diagrams = 12;
    let mut math_budget = 256 * 1024usize;
    let mut typeset = |tex: &str, block| {
        if let Some(remaining) = math_budget.checked_sub(tex.len() + 32) {
            math_budget = remaining;
            formula(tex, block)
        } else {
            format!("<code>{}</code>", escape(tex))
        }
    };
    let mut document = Document::default();
    document.write_str(concat!(
        "<style>",
        include_str!("markdown.css"),
        "</style><body><article>"
    ))?;
    let events = std::iter::from_fn(|| {
        let html = match parser.next()? {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                let mut body = String::new();
                for event in parser.by_ref() {
                    match event {
                        Event::Text(s) => body.push_str(&s),
                        Event::End(TagEnd::CodeBlock) => break,
                        _ => {}
                    }
                }
                code(&info, &body, &mut diagrams)
            }
            Event::InlineMath(tex) => typeset(&tex, false),
            Event::DisplayMath(tex) => typeset(&tex, true),
            Event::TaskListMarker(checked) => if checked { "☑ " } else { "☐ " }.to_owned(),
            event => return Some(event),
        };
        Some(Event::Html(html.into()))
    });
    html::write_html_fmt(&mut document, events)?;
    document.write_str("</article></body>")?;
    Ok(document.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unsupported_diagrams_and_untrusted_code_remain_literal() {
        let html =
            render("```mermaid\ninvalid-syntax <bad>\n```\n\n```unknown\n<script>\n```").unwrap();
        assert!(
            html.contains("invalid-syntax &lt;bad&gt;"),
            "{}",
            html.split("<article>").last().unwrap_or_default()
        );
        assert!(html.contains("&lt;script&gt;"));
        assert!(!html.contains("<script>"));
    }

    #[test]
    fn styled_gfm_keeps_code_literal_and_supports_math_and_diagrams() {
        let source = r#"# Heading

| Item | Value |
|:-----|------:|
| **bold** | ~~old~~ |

- [x] done
- [ ] next

> [!NOTE]
> Important

A footnote[^1] and $x^2$.

$$\frac{a}{b}$$

[^1]: Details

```rust
fn main() { let x = "<tag>"; }
```

```mermaid
flowchart LR
 A --> B
```
"#;
        let html = render(source).unwrap();
        for expected in [
            "<style>",
            "<h1>",
            "<table>",
            "<del>",
            "☑",
            "☐",
            "markdown-alert-note",
            "footnote-definition",
            "<msup>",
            "<mfrac>",
            "class=\"keyword\"",
            "&lt;tag&gt;",
            "data:image/svg+xml;base64,",
        ] {
            assert!(html.contains(expected), "missing {expected}");
        }
        assert!(!html.contains("<script"));
    }
}

use super::*;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use robotou_core::{cells, theme::style_for_capture};
use std::sync::LazyLock;

#[derive(Default)]
pub(super) struct Layout {
    width: usize,
    height: usize,
    rows: Vec<(usize, Line<'static>)>,
    top: usize,
    pub(super) reveal: bool,
    buttons: Vec<(std::ops::Range<u16>, &'static str)>,
}

fn accent(color: Color) -> Style {
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

fn clean(text: &str) -> String {
    static ANSI: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap());
    ANSI.replace_all(text, "")
        .replace('\t', "    ")
        .chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

impl Layout {
    pub(super) fn invalidate(&mut self) {
        self.width = 0;
    }
    pub(super) fn scroll(&mut self, delta: isize) {
        self.reveal = false;
        self.top = self
            .top
            .saturating_add_signed(delta)
            .min(self.rows.len().saturating_sub(self.height));
    }
    pub(super) fn page(&mut self, up: bool) {
        self.scroll(if up { -1 } else { 1 } * self.height.max(1) as isize);
    }
    pub(super) fn hit(&self, row: u16) -> Option<usize> {
        self.rows
            .get(self.top + usize::from(row.checked_sub(1)?))
            .map(|x| x.0)
    }
    pub(super) fn button(&self, col: u16) -> Option<&'static str> {
        self.buttons
            .iter()
            .find(|(r, _)| r.contains(&col))
            .map(|(_, cmd)| *cmd)
    }
    fn body(&mut self, i: usize, source: &str, base: Style, lang: Option<Language>) {
        // Wrapping megabytes of output at a width of one would allocate
        // millions of terminal rows. Keep the original unmodified in the document.
        let budget = 32768usize.saturating_sub(self.rows.len());
        let max_bytes = (budget * self.width).clamp(512, 512 * 1024);
        let end = source.floor_char_boundary(max_bytes.min(source.len()));
        let clipped = end < source.len();
        let source = &source[..end];
        let clean = clean(source);
        let text = clean.strip_suffix('\n').unwrap_or(&clean);
        let styles = lang
            .map(|l| highlight::highlight(l, text))
            .unwrap_or_default();
        let mut spans = styles.iter().peekable();
        let mut at = 0;
        let limit = self.rows.len() + budget.max(12);
        for line in text.split('\n') {
            let mut boundaries = line.char_indices().map(|(at, _)| at).collect::<Vec<_>>();
            boundaries.push(line.len());
            for range in cells::rows(line, self.width) {
                if self.rows.len() >= limit {
                    self.truncated(i);
                    return;
                }
                let mut row = Line::default();
                let mut pos = at + boundaries[range.start];
                let end = at + boundaries[range.end];
                while pos < end {
                    while spans.peek().is_some_and(|(r, _)| r.end <= pos) {
                        spans.next();
                    }
                    let (to, style) = match spans.peek() {
                        Some((r, _)) if r.start > pos => (r.start.min(end), base),
                        Some((r, name)) => (r.end.min(end), style_for_capture(name)),
                        _ => (end, base),
                    };
                    row.push_span(Span::styled(text[pos..to].to_owned(), style));
                    pos = to;
                }
                self.rows.push((i, row));
            }
            at += line.len() + 1;
        }
        if clipped {
            self.truncated(i);
        }
    }

    fn truncated(&mut self, i: usize) {
        self.rows.push((
            i,
            Line::styled(
                t!("Preview shortened. View JSON for details."),
                accent(Color::Yellow),
            ),
        ));
    }

    fn markdown(&mut self, i: usize, source: &str) {
        use pulldown_cmark::{Event, Parser, Tag, TagEnd};
        let mut line = String::new();
        let mut style = Style::default();
        for event in Parser::new(source) {
            match event {
                Event::Start(Tag::Heading { .. }) => style = accent(Color::LightBlue),
                Event::Start(Tag::CodeBlock(_)) => style = Style::default().fg(Color::Yellow),
                Event::Start(Tag::Item) => line.push_str("• "),
                Event::Start(Tag::Strong) => style = style.add_modifier(Modifier::BOLD),
                Event::Text(t) | Event::Code(t) | Event::Html(t) | Event::InlineHtml(t) => {
                    line.push_str(&t)
                }
                Event::Rule => line.push_str("────────"),
                Event::SoftBreak
                | Event::HardBreak
                | Event::End(
                    TagEnd::Heading(_) | TagEnd::Item | TagEnd::Paragraph | TagEnd::CodeBlock,
                ) => {
                    if !line.is_empty() {
                        self.body(i, &line, style, None);
                        line.clear();
                    }
                    style = Style::default();
                }
                _ => {}
            }
        }
        if !line.is_empty() {
            self.body(i, &line, style, None);
        }
    }

    fn picture(&mut self, i: usize, data: &Value) -> Option<()> {
        use base64::Engine;
        use image::{ImageFormat, ImageReader, Limits};
        let encoded = ["image/png", "image/jpeg"]
            .iter()
            .find_map(|k| data.get(*k))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(text(encoded).split_whitespace().collect::<String>())
            .ok()?;
        let mut reader = ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .ok()?;
        if !matches!(reader.format()?, ImageFormat::Png | ImageFormat::Jpeg) {
            return None;
        }
        let mut limits = Limits::default();
        limits.max_image_width = Some(8192);
        limits.max_image_height = Some(8192);
        limits.max_alloc = Some(48 << 20);
        reader.limits(limits);
        let decoded = reader.decode().ok()?;
        let width = decoded.width().min(self.width.min(100) as u32);
        let image = decoded.thumbnail(width, decoded.height().min(56)).to_rgb8();
        let color = |x, y| {
            let [r, g, b] = image.get_pixel(x, y).0;
            Color::Rgb(r, g, b)
        };
        for y in (0..image.height()).step_by(2) {
            let row = (0..image.width())
                .map(|x| {
                    Span::styled(
                        "▀",
                        Style::default()
                            .fg(color(x, y))
                            .bg(color(x, (y + 1).min(image.height() - 1))),
                    )
                })
                .collect::<Vec<_>>();
            self.rows.push((i, row.into()));
        }
        Some(())
    }

    fn build(&mut self, doc: &Value, width: usize, engine: Option<Engine>) {
        self.rows.clear();
        self.width = width;
        for (i, cell) in doc["cells"].as_array().unwrap().iter().enumerate() {
            let count = cell["execution_count"]
                .as_u64()
                .map(|v| v.to_string())
                .unwrap_or_else(|| " ".into());
            let source = text(&cell["source"]);
            let title = match cell["cell_type"].as_str() {
                Some("code") => format!("In [{count}]"),
                Some("markdown") => "Markdown".to_owned(),
                _ => "Raw".to_owned(),
            };
            self.rows.push((
                i,
                Line::styled(format!("{}  {title}", i + 1), accent(Color::Cyan)),
            ));
            if cell["cell_type"] == "markdown" {
                self.markdown(i, &source);
            } else {
                self.body(
                    i,
                    &source,
                    Style::default(),
                    engine
                        .filter(|_| cell["cell_type"] == "code")
                        .map(Engine::syntax),
                );
            }
            for output in cell["outputs"].as_array().into_iter().flatten() {
                let data = &output["data"];
                let error = output["output_type"] == "error" || output["name"] == "stderr";
                let color = if error { Color::LightRed } else { Color::Green };
                let label = match output["output_type"].as_str() {
                    Some("stream") => {
                        if error {
                            "stderr".into()
                        } else {
                            "stdout".into()
                        }
                    }
                    Some("error") => {
                        format!("{}: {}", text(&output["ename"]), text(&output["evalue"]))
                    }
                    _ => format!("Out [{count}]"),
                };
                self.body(i, &label, accent(color), None);
                if self.picture(i, data).is_some() {
                    continue;
                }
                if let Some(md) = data.get("text/markdown") {
                    self.markdown(i, &text(md));
                    continue;
                }
                let body = if let Some(lines) = output["traceback"].as_array() {
                    lines
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                } else if let Some(v) = output.get("text").or(data.get("text/plain")) {
                    text(v)
                } else if let Some(v) = data.get("application/json") {
                    v.to_string()
                } else if error {
                    continue;
                } else {
                    t!("Rich output hidden. View JSON for details.")
                };
                self.body(
                    i,
                    &body,
                    Style::default().fg(if error { color } else { Color::Gray }),
                    None,
                );
            }
            self.rows.push((i, Line::default()));
        }
        if self.rows.is_empty() {
            self.body(
                0,
                &t!("Empty notebook. Add a code or Markdown cell."),
                Style::default(),
                None,
            );
        }
    }
}

impl Notebook {
    pub(crate) fn render(
        &mut self,
        area: Rect,
        screen: &mut Screen,
        focused: bool,
        bars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        if area.is_empty() {
            return;
        }
        let body = Rect {
            y: area.y + 1,
            height: area.height - 1,
            ..area
        };
        let engine = self.engine();
        let n = self.cells().len();
        let status = if self.choosing.is_some() {
            t!("Switching resets variables")
        } else if let Some(i) = self.running {
            t!("Running cell {cell}…", cell = i + 1)
        } else if self.editor.is_some() {
            t!("Editing cell · Esc to finish")
        } else {
            format!("{} / {n}", (self.selected + 1).min(n))
        };
        let layout = &mut self.layout;
        layout.buttons.clear();
        let mut x = area.x;
        let mut button = |name: &str, cmd: &'static str, color| {
            let start = x;
            x = screen
                .set_stringn(
                    x,
                    area.y,
                    format!(" {name} "),
                    area.right().saturating_sub(x) as usize,
                    accent(color),
                )
                .0;
            if x > start {
                layout.buttons.push((start - area.x..x - area.x, cmd));
            }
        };
        if let Some(current) = self.choosing {
            for (i, e) in Engine::ALL.iter().enumerate() {
                if area.width < 28 && current != i {
                    continue;
                }
                let title = if current == i {
                    format!("[{}]", e.title())
                } else {
                    e.title().to_string()
                };
                button(
                    &title,
                    e.choice(),
                    if current == i {
                        Color::Green
                    } else {
                        Color::Gray
                    },
                );
            }
        } else if self.running.is_some() {
            button(tr("Stop"), "notebook.stop", Color::LightRed);
        } else if self.editor.is_some() {
            button(tr("Done"), "notebook.done", Color::Green);
        } else {
            button(tr("Run cell"), "notebook.run", Color::Green);
            button(tr("Run all cells"), "notebook.all", Color::Cyan);
            button(
                engine.map_or(tr("Choose notebook kernel"), Engine::title),
                "notebook.kernel",
                Color::Yellow,
            );
            button(tr("+ Code"), "notebook.code", Color::LightBlue);
            button(tr("+ Markdown"), "notebook.markdown", Color::LightBlue);
        }
        screen.set_stringn(
            x,
            area.y,
            status,
            area.right().saturating_sub(x) as usize,
            Style::default(),
        );
        if let Some(edit) = &mut self.editor {
            edit.render(body, screen, focused, bars);
            return;
        }
        let width = usize::from(body.width.saturating_sub(2).max(1));

        let layout = &mut self.layout;
        layout.height = body.height as usize;
        if layout.width != width {
            layout.build(&self.doc, width, engine);
            layout.reveal = true;
        }
        if layout.reveal {
            let start = layout.rows.partition_point(|(i, _)| *i < self.selected);
            let end = layout.rows.partition_point(|(i, _)| *i <= self.selected);
            if start < layout.top || end > layout.top + layout.height {
                layout.top = start.min(end.saturating_sub(layout.height));
                if start + layout.height < end {
                    layout.top = start;
                }
            }
        }
        layout.scroll(0);
        for (y, (i, line)) in (body.y..body.bottom()).zip(layout.rows.iter().skip(layout.top)) {
            if *i == self.selected {
                screen.set_string(body.x, y, "▎", accent(Color::Cyan));
            }
            if body.width > 2 {
                screen.set_line(body.x + 2, y, line, body.width - 2);
            }
        }
    }
}

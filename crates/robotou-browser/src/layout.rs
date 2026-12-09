//! HTML to styled lines. [`layout`] walks the parsed DOM and produces a [`Doc`] for one width:
//! wrapped lines of styled spans, numbered links and form fields (one shared number sequence, in
//! document order), anchors for `#fragment` jumps, and forms that can build their submission.
//!
//! Rendering is deliberately simple and deterministic: block elements break lines, inline text is
//! whitespace-collapsed (except in `pre`), tables are a grid that falls back to `header: value`
//! lines when too narrow, and forms are drawn as small boxes (`[____]`, `[x]`, `(•)`, `[Submit]`).

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::style::{Color, Modifier, Style};
use robotou_core::theme::style_for_capture;
use scraper::{ElementRef, Html, Node, Selector};
use url::Url;

use crate::fetch::{FetchRequest, Method};
use crate::wrap::{
    cells_of, cells_width, spans_of, text_width, trim_end, wrap, wrap_cancellable, Cell,
};

/// What a span belongs to: a link or a form field, by its number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanRef {
    Link(usize),
    Field(usize),
}

/// One rendered line: `(text, style, reference)` spans.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DocLine {
    pub spans: Vec<(String, Style, Option<SpanRef>)>,
}

impl DocLine {
    /// The text of the line without styles.
    pub fn text(&self) -> String {
        self.spans.iter().map(|(t, _, _)| t.as_str()).collect()
    }
}

/// A link. `n` is the number shown as `[n]`. `line` and `cols` locate its first piece; `segments`
/// lists every piece (a link that wraps has several).
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub n: usize,
    pub href: Url,
    /// Visible text, without the `[n]` marker.
    pub text: String,
    pub line: usize,
    pub cols: Range<usize>,
    pub segments: Vec<(usize, Range<usize>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    Password,
    /// Not rendered and not numbered; only kept for submission.
    Hidden,
    Checkbox,
    Radio,
    Select,
    Textarea,
    Submit,
    Button,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectOption {
    pub label: String,
    pub value: String,
}

/// A form control. `n` is its number (0 for hidden fields). `value` is the text of a text-like
/// control, the submitted value of a checkbox or radio, or the label of a button.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub n: usize,
    pub kind: FieldKind,
    pub name: Option<String>,
    pub value: String,
    pub checked: bool,
    pub options: Vec<SelectOption>,
    /// Index into `options` of the chosen option (selects).
    pub selected: usize,
    pub disabled: bool,
    /// Index into [`Doc::forms`].
    pub form: Option<usize>,
    pub line: usize,
    pub cols: Range<usize>,
    pub segments: Vec<(usize, Range<usize>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormMethod {
    Get,
    Post,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Form {
    /// Resolved `action`, or the page URL when there is none.
    pub action: Url,
    pub method: FormMethod,
    /// Indices into [`Doc::fields`], in document order.
    pub fields: Vec<usize>,
}

/// A laid-out page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Doc {
    pub title: String,
    pub lines: Vec<DocLine>,
    pub links: Vec<Link>,
    pub fields: Vec<Field>,
    pub forms: Vec<Form>,
    /// `id` (and `a name`) to the line where the element starts.
    pub anchors: HashMap<String, usize>,
}

impl Doc {
    /// The link numbered `n`.
    pub fn link(&self, n: usize) -> Option<&Link> {
        self.links.iter().find(|l| l.n == n)
    }

    /// The visible field numbered `n`.
    pub fn field(&self, n: usize) -> Option<&Field> {
        if n == 0 {
            return None;
        }
        self.fields.iter().find(|f| f.n == n)
    }

    /// All lines as plain text, joined with newlines.
    pub fn plain_text(&self) -> String {
        self.lines
            .iter()
            .map(DocLine::text)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Form {
    /// The request that submitting this form produces. `fields` is the current state of the
    /// document's fields (indices in `self.fields` refer to it). `submitter` is the number of the
    /// submit button that was used, if any; only that button's name and value are sent.
    ///
    /// GET puts the data in the query of `action` (replacing any query there). POST sends
    /// `application/x-www-form-urlencoded`. Unchecked boxes, unselected radios, disabled and
    /// unnamed controls, and buttons other than the submitter are left out.
    pub fn submission(&self, fields: &[Field], submitter: Option<usize>) -> FetchRequest {
        let mut pairs: Vec<(String, String)> = Vec::new();
        for &i in &self.fields {
            let Some(field) = fields.get(i) else { continue };
            if field.disabled {
                continue;
            }
            let Some(name) = field.name.as_deref() else {
                continue;
            };
            match field.kind {
                FieldKind::Text | FieldKind::Password | FieldKind::Hidden | FieldKind::Textarea => {
                    pairs.push((name.to_string(), field.value.clone()));
                }
                FieldKind::Checkbox | FieldKind::Radio => {
                    if field.checked {
                        pairs.push((name.to_string(), field.value.clone()));
                    }
                }
                FieldKind::Select => {
                    if let Some(option) = field.options.get(field.selected) {
                        pairs.push((name.to_string(), option.value.clone()));
                    }
                }
                FieldKind::Submit => {
                    if submitter.is_some() && submitter == Some(field.n) {
                        pairs.push((name.to_string(), field.value.clone()));
                    }
                }
                FieldKind::Button => {}
            }
        }
        match self.method {
            FormMethod::Get => {
                let mut url = self.action.clone();
                if pairs.is_empty() {
                    url.set_query(None);
                } else {
                    url.set_query(Some(&encode_pairs(&pairs)));
                }
                FetchRequest::get(url)
            }
            FormMethod::Post => FetchRequest {
                url: self.action.clone(),
                method: Method::Post { form: pairs },
                referer: None,
            },
        }
    }
}

fn encode_pairs(pairs: &[(String, String)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

/// A document after the width-independent reading needed before layout.
pub struct PreparedDoc {
    source: PreparedSource,
}

enum PreparedSource {
    Html {
        document: Html,
        title: String,
        base: Url,
    },
    Text(Vec<PreparedTextLine>),
}

struct PreparedTextLine {
    indent: usize,
    body: Vec<Cell>,
}

impl PreparedDoc {
    /// Parses HTML and keeps the tree for layouts at more than one width.
    pub fn html(html: &str, base: &Url) -> Self {
        let document = Html::parse_document(html);
        let title_sel = selector("title");
        let title = document
            .select(&title_sel)
            .next()
            .map(|t| collapse_ws(&t.text().collect::<String>()))
            .unwrap_or_default();
        let base_sel = selector("base[href]");
        let base = document
            .select(&base_sel)
            .next()
            .and_then(|b| b.attr("href"))
            .and_then(|href| base.join(href.trim()).ok())
            .unwrap_or_else(|| base.clone());
        Self {
            source: PreparedSource::Html {
                document,
                title,
                base,
            },
        }
    }

    /// Expands tabs and makes cells once for layouts at more than one width.
    pub fn text(text: &str) -> Self {
        let lines = text
            .lines()
            .map(|raw| {
                let expanded = expand_tabs(raw);
                let indent = expanded.chars().take_while(|c| *c == ' ').count();
                PreparedTextLine {
                    indent,
                    body: cells_of(&expanded[indent..], Style::default(), None),
                }
            })
            .collect();
        Self {
            source: PreparedSource::Text(lines),
        }
    }

    /// Lays out the prepared document, stopping when `cancel` is set.
    pub fn layout(&self, width: u16, cancel: &AtomicBool) -> Option<Doc> {
        match &self.source {
            PreparedSource::Html {
                document,
                title,
                base,
            } => {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let mut builder = Builder::new(base.clone(), usize::from(width), Some(cancel));
                builder.element(document.root_element());
                builder.finish(title.clone())
            }
            PreparedSource::Text(lines) => layout_prepared_text(lines, width, Some(cancel)),
        }
    }
}

/// Lays out an HTML page for `width` columns. `base` is the page URL; a `<base href>` in the
/// document takes precedence for relative links and forms.
pub fn layout(html: &str, base: &Url, width: u16) -> Doc {
    let prepared = PreparedDoc::html(html, base);
    let cancel = AtomicBool::new(false);
    prepared
        .layout(width, &cancel)
        .expect("an uncancelled layout")
}

/// Lays out an HTML page, returning `None` when `cancel` is set during the tree walk.
pub fn layout_cancellable(html: &str, base: &Url, width: u16, cancel: &AtomicBool) -> Option<Doc> {
    let prepared = PreparedDoc::html(html, base);
    prepared.layout(width, cancel)
}

/// Lays out plain text for `width` columns. Each line keeps its leading indentation; long lines
/// wrap with the same indentation. Tabs expand to 8-column stops.
pub fn layout_text(text: &str, width: u16) -> Doc {
    let prepared = PreparedDoc::text(text);
    layout_prepared_text(
        match &prepared.source {
            PreparedSource::Text(lines) => lines,
            PreparedSource::Html { .. } => unreachable!(),
        },
        width,
        None,
    )
    .expect("an uncancelled layout")
}

/// Lays out plain text, returning `None` when `cancel` is set while wrapping it.
pub fn layout_text_cancellable(text: &str, width: u16, cancel: &AtomicBool) -> Option<Doc> {
    PreparedDoc::text(text).layout(width, cancel)
}

fn layout_prepared_text(
    prepared: &[PreparedTextLine],
    width: u16,
    cancel: Option<&AtomicBool>,
) -> Option<Doc> {
    let width = usize::from(width).max(1);
    let mut lines = Vec::new();
    for line in prepared {
        if cancelled(cancel) {
            return None;
        }
        if line.body.is_empty() {
            lines.push(DocLine::default());
            continue;
        }
        let pad = cells_of(&" ".repeat(line.indent), Style::default(), None);
        let wrapped = match cancel {
            Some(cancel) => {
                wrap_cancellable(&line.body, width.saturating_sub(line.indent).max(1), cancel)?
            }
            None => wrap(&line.body, width.saturating_sub(line.indent).max(1)),
        };
        for part in &wrapped {
            if cancelled(cancel) {
                return None;
            }
            let mut cells = pad.clone();
            cells.extend(part.iter().copied());
            lines.push(DocLine {
                spans: spans_of(&cells),
            });
        }
    }
    let mut links = Vec::new();
    let mut fields = Vec::new();
    locate_items(&lines, &mut links, &mut fields, cancel)?;
    Some(Doc {
        lines,
        links,
        fields,
        ..Doc::default()
    })
}

fn cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn expand_tabs(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        match ch {
            '\t' => {
                let col = text_width(&out);
                out.extend(std::iter::repeat_n(' ', 8 - col % 8));
            }
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

fn selector(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Elements that are never shown.
const SKIPPED: &[&str] = &[
    "script", "style", "noscript", "template", "head", "svg", "title", "iframe", "object", "embed",
    "canvas", "audio", "video", "datalist", "meta", "link",
];

/// Whether an element is a block and whether it is a paragraph (a blank line before and after).
fn block_paragraph(name: &str) -> Option<bool> {
    match name {
        "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "pre" | "blockquote" | "table" | "ul"
        | "ol" | "dl" | "figure" | "hr" | "form" => Some(true),
        "div" | "section" | "article" | "header" | "footer" | "main" | "aside" | "nav" | "li"
        | "dt" | "dd" | "address" | "center" | "figcaption" | "details" | "summary"
        | "fieldset" | "legend" => Some(false),
        _ => None,
    }
}

fn is_hidden(el: ElementRef) -> bool {
    if el.value().attr("hidden").is_some() || el.attr("aria-hidden") == Some("true") {
        return true;
    }
    el.attr("style").is_some_and(|s| {
        s.to_ascii_lowercase()
            .replace(char::is_whitespace, "")
            .contains("display:none")
    })
}

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

fn bold() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

fn link_style() -> Style {
    style_for_capture("text.uri")
}

fn code_style() -> Style {
    style_for_capture("string")
}

fn pre_style() -> Style {
    Style::default().bg(Color::Indexed(236))
}

fn inline_style(name: &str) -> Style {
    match name {
        "strong" | "b" => bold(),
        "em" | "i" | "cite" | "var" | "dfn" => Style::default().add_modifier(Modifier::ITALIC),
        "u" | "ins" => Style::default().add_modifier(Modifier::UNDERLINED),
        "s" | "del" | "strike" => Style::default().add_modifier(Modifier::CROSSED_OUT),
        "code" | "kbd" | "samp" | "tt" => code_style(),
        "dt" | "th" => bold(),
        _ => Style::default(),
    }
}

fn heading_style(name: &str) -> Style {
    match name {
        "h1" => bold().add_modifier(Modifier::UNDERLINED),
        "h2" => bold(),
        _ => bold().add_modifier(Modifier::DIM),
    }
}

/// Columns of a table are never narrower than this (before they are turned into a list).
const MIN_COL: usize = 6;

struct TCell {
    header: bool,
    content: Vec<Cell>,
}

struct ListCtx {
    ordered: bool,
    next: usize,
}

struct LinkCtx {
    n: usize,
    text: String,
}

/// A prefix repeated on every line of a block: a blockquote bar or a list indentation.
struct Frame {
    text: String,
    style: Style,
}

struct Builder<'a> {
    width: usize,
    cancel: Option<&'a AtomicBool>,
    base: Url,
    lines: Vec<DocLine>,
    /// Whether each entry of `lines` is blank (no visible text).
    blank: Vec<bool>,
    /// Pending inline cells of the current line.
    buf: Vec<Cell>,
    style: Style,
    frames: Vec<Frame>,
    /// Bullet or number for the next line: `(frame index, text)`, consumed by the first line.
    marker: Option<(usize, String)>,
    lists: Vec<ListCtx>,
    links: Vec<Link>,
    link_stack: Vec<LinkCtx>,
    fields: Vec<Field>,
    forms: Vec<Form>,
    cur_form: Option<usize>,
    anchors: HashMap<String, usize>,
    next_n: usize,
    want_blank: bool,
    /// Frames that a pending blank line is drawn with (its container, not the content after it).
    blank_depth: usize,
    /// Ids of elements seen since the last line with text; they point at the next such line.
    pending_anchors: Vec<String>,
    pre: usize,
    skip_newline: bool,
    /// Greater than zero while a table cell is being collected: lines are not produced.
    cell_mode: usize,
}

impl<'a> Builder<'a> {
    fn new(base: Url, width: usize, cancel: Option<&'a AtomicBool>) -> Self {
        Self {
            width: width.max(1),
            cancel,
            base,
            lines: Vec::new(),
            blank: Vec::new(),
            buf: Vec::new(),
            style: Style::default(),
            frames: Vec::new(),
            marker: None,
            lists: Vec::new(),
            links: Vec::new(),
            link_stack: Vec::new(),
            fields: Vec::new(),
            forms: Vec::new(),
            cur_form: None,
            anchors: HashMap::new(),
            next_n: 0,
            want_blank: false,
            blank_depth: 0,
            pending_anchors: Vec::new(),
            pre: 0,
            skip_newline: false,
            cell_mode: 0,
        }
    }

    fn finish(mut self, title: String) -> Option<Doc> {
        if self.stopped() {
            return None;
        }
        self.flush(false);
        while self.blank.last() == Some(&true) {
            self.blank.pop();
            self.lines.pop();
        }
        let end = self.lines.len();
        for id in self.pending_anchors.drain(..) {
            self.anchors.entry(id).or_insert(end);
        }
        self.links.sort_by_key(|l| l.n);
        locate_items(&self.lines, &mut self.links, &mut self.fields, self.cancel)?;
        Some(Doc {
            title,
            lines: self.lines,
            links: self.links,
            fields: self.fields,
            forms: self.forms,
            anchors: self.anchors,
        })
    }

    fn stopped(&self) -> bool {
        cancelled(self.cancel)
    }

    fn next_number(&mut self) -> usize {
        self.next_n += 1;
        self.next_n
    }

    // ----- lines ------------------------------------------------------------------------------

    fn prefix_width(&self) -> usize {
        self.frames.iter().map(|f| text_width(&f.text)).sum()
    }

    /// The outermost `depth` frames as cells.
    fn prefix_cells_to(&self, depth: usize) -> Vec<Cell> {
        let mut out = Vec::new();
        for frame in &self.frames[..depth.min(self.frames.len())] {
            out.extend(cells_of(&frame.text, frame.style, None));
        }
        out
    }

    /// The frames as cells. The first line of a block takes the marker in place of its frame.
    fn prefix_cells(&mut self, first: bool) -> Vec<Cell> {
        let marker = if first { self.marker.take() } else { None };
        let mut out = Vec::new();
        for (i, frame) in self.frames.iter().enumerate() {
            let text = match &marker {
                Some((idx, text)) if *idx == i => text.as_str(),
                _ => frame.text.as_str(),
            };
            out.extend(cells_of(text, frame.style, None));
        }
        out
    }

    fn push_line(&mut self, cells: Vec<Cell>, content: bool) {
        let cells = if content {
            let line = self.lines.len();
            for id in self.pending_anchors.drain(..) {
                self.anchors.entry(id).or_insert(line);
            }
            cells
        } else {
            trim_end(&cells)
        };
        self.lines.push(DocLine {
            spans: spans_of(&cells),
        });
        self.blank.push(!content);
    }

    /// Marks that a blank line should separate the content before from the content after, drawn
    /// with the frames of the outermost container involved.
    fn want_blank_here(&mut self) {
        let depth = self.frames.len();
        self.blank_depth = if self.want_blank {
            self.blank_depth.min(depth)
        } else {
            depth
        };
        self.want_blank = true;
    }

    /// Turns pending inline cells into lines. `force` also emits a line when there is no text
    /// (a `<br>`, or a line of a `pre` block).
    fn flush(&mut self, force: bool) {
        if self.cell_mode > 0 {
            if self.buf.last().is_some_and(|c| !c.is_space()) {
                self.buf.push(Cell::new(' ', Style::default(), None));
            }
            return;
        }
        let content = self.buf.iter().any(|c| !c.is_space());
        if !content && !force {
            self.buf.clear();
            return;
        }
        if content && self.want_blank && self.blank.last() == Some(&false) {
            let cells = self.prefix_cells_to(self.blank_depth);
            self.push_line(cells, false);
        }
        if content {
            self.want_blank = false;
        }
        let body: Vec<Vec<Cell>> = if !content {
            vec![Vec::new()]
        } else if self.pre > 0 {
            vec![trim_end(&self.buf)]
        } else {
            let avail = self.width.saturating_sub(self.prefix_width()).max(1);
            match self.cancel {
                Some(cancel) => match wrap_cancellable(&self.buf, avail, cancel) {
                    Some(body) => body,
                    None => return,
                },
                None => wrap(&self.buf, avail),
            }
        };
        self.buf.clear();
        for (i, line) in body.into_iter().enumerate() {
            let mut cells = self.prefix_cells(i == 0);
            let has = line.iter().any(|c| !c.is_space());
            cells.extend(line);
            self.push_line(cells, has);
        }
    }

    /// A finished line that is not wrapped (table rows).
    fn emit_plain(&mut self, body: Vec<Cell>) {
        let has = body.iter().any(|c| !c.is_space());
        let mut cells = self.prefix_cells(false);
        cells.extend(body);
        self.push_line(cells, has);
    }

    fn block_start(&mut self, paragraph: bool) {
        self.flush(false);
        if paragraph && self.cell_mode == 0 {
            self.want_blank_here();
        }
    }

    fn block_end(&mut self, paragraph: bool) {
        self.flush(false);
        if paragraph && self.cell_mode == 0 {
            self.want_blank_here();
        }
    }

    fn anchor(&mut self, el: ElementRef) {
        for attr in ["id", "name"] {
            if attr == "name" && el.value().name() != "a" {
                continue;
            }
            if let Some(id) = el.attr(attr).filter(|s| !s.is_empty()) {
                self.pending_anchors.push(id.to_string());
            }
        }
    }

    // ----- inline text ------------------------------------------------------------------------

    fn push(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        if let Some(link) = self.link_stack.last_mut() {
            link.text.push(ch);
        }
        let r = self.link_stack.last().map(|l| SpanRef::Link(l.n));
        self.buf.push(Cell::new(ch, self.style, r));
    }

    fn text(&mut self, s: &str) {
        let s = if std::mem::take(&mut self.skip_newline) {
            s.strip_prefix('\n').unwrap_or(s)
        } else {
            s
        };
        if self.pre > 0 {
            for (index, ch) in s.chars().enumerate() {
                if index.is_multiple_of(256) && self.stopped() {
                    return;
                }
                match ch {
                    '\n' => self.flush(true),
                    '\r' => {}
                    '\t' => {
                        let col = cells_width(&self.buf);
                        for _ in 0..(8 - col % 8) {
                            self.push(' ');
                        }
                    }
                    c => self.push(c),
                }
            }
            return;
        }
        for (index, ch) in s.chars().enumerate() {
            if index.is_multiple_of(256) && self.stopped() {
                return;
            }
            if matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{0C}') {
                if self.buf.last().is_some_and(|c| !c.is_space()) {
                    self.push(' ');
                }
            } else {
                self.push(ch);
            }
        }
    }

    fn text_styled(&mut self, s: &str, style: Style) {
        let saved = self.style;
        self.style = saved.patch(style);
        self.text(s);
        self.style = saved;
    }

    fn resolve(&self, href: &str) -> Option<Url> {
        self.base
            .join(href.trim())
            .ok()
            .filter(|u| u.scheme() != "javascript")
    }

    // ----- tree walk --------------------------------------------------------------------------

    fn children(&mut self, el: ElementRef) {
        for child in el.children() {
            if self.stopped() {
                return;
            }
            match child.value() {
                Node::Text(t) => self.text(t),
                Node::Element(_) => {
                    if let Some(e) = ElementRef::wrap(child) {
                        self.element(e);
                    }
                }
                _ => {}
            }
        }
    }

    fn element(&mut self, el: ElementRef) {
        if self.stopped() {
            return;
        }
        let name = el.value().name();
        if SKIPPED.contains(&name) || is_hidden(el) {
            return;
        }
        self.skip_newline = false;
        // Nested lists are tight: no blank line between an item and its sub-list.
        let paragraph = if matches!(name, "ul" | "ol") {
            Some(self.lists.is_empty())
        } else {
            block_paragraph(name)
        };
        if let Some(p) = paragraph {
            self.block_start(p);
        }
        self.anchor(el);
        self.dispatch(el, name);
        if let Some(p) = paragraph {
            self.block_end(p);
        }
    }

    fn dispatch(&mut self, el: ElementRef, name: &str) {
        match name {
            "br" => self.flush(true),
            "hr" => self.rule(),
            "img" => self.image(el),
            "input" => self.input(el),
            "select" => self.select(el),
            "textarea" => self.textarea(el),
            "button" => self.button(el),
            "a" => self.link(el),
            "form" => self.form(el),
            "table" => self.table(el),
            "ul" => self.list(el, false),
            "ol" => self.list(el, true),
            "li" => self.item(el),
            "dd" => {
                self.frames.push(Frame {
                    text: "  ".to_string(),
                    style: Style::default(),
                });
                self.children(el);
                self.flush(false);
                self.frames.pop();
            }
            "blockquote" => {
                self.frames.push(Frame {
                    text: "│ ".to_string(),
                    style: dim(),
                });
                self.children(el);
                self.flush(false);
                self.frames.pop();
            }
            "pre" => self.preformatted(el),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let saved = self.style;
                self.style = saved.patch(heading_style(name));
                self.children(el);
                self.style = saved;
            }
            _ => {
                let saved = self.style;
                self.style = saved.patch(inline_style(name));
                self.children(el);
                self.style = saved;
            }
        }
    }

    fn rule(&mut self) {
        let w = self.width.saturating_sub(self.prefix_width()).max(1);
        self.buf = cells_of(&"─".repeat(w), dim(), None);
        self.flush(false);
    }

    fn preformatted(&mut self, el: ElementRef) {
        self.pre += 1;
        self.skip_newline = true;
        let saved = self.style;
        self.style = saved.patch(pre_style());
        self.children(el);
        self.flush(false);
        self.style = saved;
        self.pre -= 1;
    }

    fn list(&mut self, el: ElementRef, ordered: bool) {
        let next = el
            .attr("start")
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(1);
        self.lists.push(ListCtx { ordered, next });
        self.children(el);
        self.flush(false);
        self.lists.pop();
    }

    fn item(&mut self, el: ElementRef) {
        if self.cell_mode > 0 {
            self.children(el);
            return;
        }
        let marker = match self.lists.last_mut() {
            Some(list) if list.ordered => {
                let text = format!("{}. ", list.next);
                list.next += 1;
                text
            }
            _ => "• ".to_string(),
        };
        let indent = " ".repeat(text_width(&marker));
        self.frames.push(Frame {
            text: indent,
            style: Style::default(),
        });
        let idx = self.frames.len() - 1;
        self.marker = Some((idx, marker));
        self.children(el);
        let pending = matches!(self.marker, Some((i, _)) if i == idx);
        self.flush(pending);
        if pending {
            self.marker = None;
        }
        self.frames.pop();
    }

    // ----- links and images -------------------------------------------------------------------

    fn link(&mut self, el: ElementRef) {
        let Some(href) = el.attr("href").and_then(|h| self.resolve(h)) else {
            self.children(el);
            return;
        };
        let n = self.next_number();
        self.link_stack.push(LinkCtx {
            n,
            text: String::new(),
        });
        let saved = self.style;
        self.style = saved.patch(link_style());
        self.children(el);
        self.style = saved;
        let ctx = self.link_stack.pop();
        let text = ctx.map(|c| collapse_ws(&c.text)).unwrap_or_default();
        self.links.push(Link {
            n,
            href,
            text,
            line: 0,
            cols: 0..0,
            segments: Vec::new(),
        });
        self.buf
            .extend(cells_of(&format!("[{n}]"), dim(), Some(SpanRef::Link(n))));
    }

    fn image(&mut self, el: ElementRef) {
        let text = match el.attr("alt") {
            Some(alt) => {
                let alt = collapse_ws(alt);
                if alt.is_empty() {
                    return;
                }
                format!("[img: {alt}]")
            }
            None => {
                if !self.link_stack.is_empty() {
                    return;
                }
                "[img]".to_string()
            }
        };
        self.text_styled(&text, dim());
    }

    // ----- forms ------------------------------------------------------------------------------

    fn form(&mut self, el: ElementRef) {
        let action = el
            .attr("action")
            .and_then(|a| self.base.join(a.trim()).ok())
            .unwrap_or_else(|| self.base.clone());
        let method = if el
            .attr("method")
            .is_some_and(|m| m.trim().eq_ignore_ascii_case("post"))
        {
            FormMethod::Post
        } else {
            FormMethod::Get
        };
        let idx = self.forms.len();
        self.forms.push(Form {
            action,
            method,
            fields: Vec::new(),
        });
        let saved = self.cur_form.replace(idx);
        self.children(el);
        self.cur_form = saved;
    }

    fn new_field(&self, kind: FieldKind, name: Option<&str>, value: String) -> Field {
        Field {
            n: 0,
            kind,
            name: name.filter(|n| !n.is_empty()).map(str::to_string),
            value,
            checked: false,
            options: Vec::new(),
            selected: 0,
            disabled: false,
            form: self.cur_form,
            line: 0,
            cols: 0..0,
            segments: Vec::new(),
        }
    }

    /// Stores a field, attaches it to the current form and draws it.
    fn add_field(&mut self, field: Field) {
        let idx = self.fields.len();
        if let Some(form) = self.cur_form {
            self.forms[form].fields.push(idx);
        }
        self.fields.push(field);
        self.render_field(idx);
    }

    fn input(&mut self, el: ElementRef) {
        let kind_attr = el
            .attr("type")
            .unwrap_or("text")
            .trim()
            .to_ascii_lowercase();
        let name = el.attr("name");
        let value = el.attr("value").unwrap_or("").to_string();
        let kind = match kind_attr.as_str() {
            "hidden" => FieldKind::Hidden,
            "checkbox" => FieldKind::Checkbox,
            "radio" => FieldKind::Radio,
            "submit" | "image" => FieldKind::Submit,
            "reset" | "button" | "file" => FieldKind::Button,
            "password" => FieldKind::Password,
            _ => FieldKind::Text,
        };
        let value = match kind {
            FieldKind::Checkbox | FieldKind::Radio => {
                if value.is_empty() {
                    "on".to_string()
                } else {
                    value
                }
            }
            FieldKind::Submit if value.is_empty() => el.attr("alt").unwrap_or("Submit").to_string(),
            FieldKind::Button if value.is_empty() => match kind_attr.as_str() {
                "reset" => "Reset".to_string(),
                "file" => "Choose file".to_string(),
                _ => "Button".to_string(),
            },
            _ => value,
        };
        let mut field = self.new_field(kind, name, value);
        field.checked = el.attr("checked").is_some();
        field.disabled = el.attr("disabled").is_some();
        self.add_field(field);
    }

    fn button(&mut self, el: ElementRef) {
        let kind_attr = el
            .attr("type")
            .unwrap_or("submit")
            .trim()
            .to_ascii_lowercase();
        let kind = if kind_attr == "button" || kind_attr == "reset" {
            FieldKind::Button
        } else {
            FieldKind::Submit
        };
        let label = collapse_ws(&el.text().collect::<String>());
        let value = el.attr("value").map(str::to_string).unwrap_or_else(|| {
            if label.is_empty() {
                "Submit".to_string()
            } else {
                label
            }
        });
        let mut field = self.new_field(kind, el.attr("name"), value);
        field.disabled = el.attr("disabled").is_some();
        self.add_field(field);
    }

    fn textarea(&mut self, el: ElementRef) {
        let raw: String = el.text().collect();
        let value = raw.strip_prefix('\n').unwrap_or(&raw).to_string();
        let mut field = self.new_field(FieldKind::Textarea, el.attr("name"), value);
        field.disabled = el.attr("disabled").is_some();
        self.add_field(field);
    }

    fn select(&mut self, el: ElementRef) {
        let option_sel = selector("option");
        let mut options = Vec::new();
        let mut selected = None;
        for opt in el.select(&option_sel) {
            let label = collapse_ws(&opt.text().collect::<String>());
            let value = opt
                .attr("value")
                .map_or_else(|| label.clone(), str::to_string);
            if opt.attr("selected").is_some() {
                selected = Some(options.len());
            }
            options.push(SelectOption { label, value });
        }
        let mut field = self.new_field(FieldKind::Select, el.attr("name"), String::new());
        field.selected = selected.unwrap_or(0);
        field.options = options;
        field.disabled = el.attr("disabled").is_some();
        self.add_field(field);
    }

    /// Draws the field numbered next, unless it is hidden.
    fn render_field(&mut self, idx: usize) {
        if self.fields[idx].kind == FieldKind::Hidden {
            return;
        }
        let n = self.next_number();
        self.fields[idx].n = n;
        let f = &self.fields[idx];
        let (text, style) = match f.kind {
            FieldKind::Text | FieldKind::Password => {
                let shown = if f.kind == FieldKind::Password {
                    "*".repeat(f.value.chars().count())
                } else {
                    f.value.clone()
                };
                let pad = 12usize.saturating_sub(text_width(&shown));
                (format!("[{shown}{}]", "_".repeat(pad)), Style::default())
            }
            FieldKind::Checkbox => (
                if f.checked { "[x]" } else { "[ ]" }.to_string(),
                Style::default(),
            ),
            FieldKind::Radio => (
                if f.checked { "(•)" } else { "( )" }.to_string(),
                Style::default(),
            ),
            FieldKind::Select => {
                let label = f.options.get(f.selected).map_or("", |o| o.label.as_str());
                (format!("[{label} ▾]"), Style::default())
            }
            FieldKind::Textarea => ("[…]".to_string(), Style::default()),
            FieldKind::Submit => (format!("[ {} ]", f.value), bold()),
            FieldKind::Button => (format!("[ {} ]", f.value), Style::default()),
            FieldKind::Hidden => return,
        };
        let style = if f.disabled {
            style.patch(dim())
        } else {
            style
        };
        self.buf
            .extend(cells_of(&text, style, Some(SpanRef::Field(n))));
    }

    // ----- tables -----------------------------------------------------------------------------

    fn table(&mut self, el: ElementRef) {
        if self.cell_mode > 0 {
            self.children(el);
            return;
        }
        for caption in el
            .children()
            .filter_map(ElementRef::wrap)
            .filter(|c| c.value().name() == "caption")
        {
            self.children(caption);
            self.block_end(true);
        }
        let mut rows: Vec<Vec<TCell>> = Vec::new();
        self.collect_rows(el, &mut rows);
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 {
            return;
        }
        let avail = self.width.saturating_sub(self.prefix_width()).max(1);
        let seps = 3 * (cols - 1);
        if avail < cols * MIN_COL + seps {
            self.table_as_list(&rows);
            return;
        }
        let room = avail - seps;
        let maxw: Vec<usize> = (0..cols)
            .map(|c| {
                rows.iter()
                    .filter_map(|r| r.get(c))
                    .map(|t| cells_width(&t.content))
                    .max()
                    .unwrap_or(0)
                    .max(1)
            })
            .collect();
        let widths = fit_columns(&maxw, room);
        let header_rows = rows
            .iter()
            .take_while(|r| r.iter().any(|t| t.header))
            .count();
        for (ri, row) in rows.iter().enumerate() {
            if self.stopped() {
                return;
            }
            let mut wrapped: Vec<Vec<Vec<Cell>>> = Vec::with_capacity(cols);
            for (c, &width) in widths.iter().enumerate().take(cols) {
                let lines = match row.get(c) {
                    Some(cell) => match self.cancel {
                        Some(cancel) => match wrap_cancellable(&cell.content, width, cancel) {
                            Some(lines) => lines,
                            None => return,
                        },
                        None => wrap(&cell.content, width),
                    },
                    None => Vec::new(),
                };
                wrapped.push(lines);
            }
            let height = wrapped.iter().map(Vec::len).max().unwrap_or(0).max(1);
            for line in 0..height {
                let mut body = Vec::new();
                for (c, column) in wrapped.iter().enumerate() {
                    if c > 0 {
                        body.extend(cells_of(" │ ", dim(), None));
                    }
                    let mut seg = column.get(line).cloned().unwrap_or_default();
                    let pad = widths[c].saturating_sub(cells_width(&seg));
                    seg.extend(std::iter::repeat_n(
                        Cell::new(' ', Style::default(), None),
                        pad,
                    ));
                    body.extend(seg);
                }
                self.emit_plain(trim_end(&body));
            }
            if header_rows > 0 && ri + 1 == header_rows {
                let rule = widths
                    .iter()
                    .map(|w| "─".repeat(*w))
                    .collect::<Vec<_>>()
                    .join("─┼─");
                self.emit_plain(cells_of(&rule, dim(), None));
            }
        }
    }

    fn collect_rows(&mut self, el: ElementRef, rows: &mut Vec<Vec<TCell>>) {
        for child in el.children().filter_map(ElementRef::wrap) {
            if self.stopped() {
                return;
            }
            if is_hidden(child) {
                continue;
            }
            match child.value().name() {
                "thead" | "tbody" | "tfoot" => self.collect_rows(child, rows),
                "tr" => {
                    let mut row = Vec::new();
                    for cell in child.children().filter_map(ElementRef::wrap) {
                        if self.stopped() {
                            return;
                        }
                        let header = match cell.value().name() {
                            "th" => true,
                            "td" => false,
                            _ => continue,
                        };
                        if is_hidden(cell) {
                            continue;
                        }
                        let content = self.capture_cell(cell, header);
                        row.push(TCell { header, content });
                    }
                    rows.push(row);
                }
                _ => {}
            }
        }
    }

    /// The inline cells of one table cell, collected without producing lines.
    fn capture_cell(&mut self, el: ElementRef, header: bool) -> Vec<Cell> {
        let saved_buf = std::mem::take(&mut self.buf);
        let saved_style = self.style;
        if header {
            self.style = saved_style.patch(bold());
        }
        self.cell_mode += 1;
        self.children(el);
        self.cell_mode -= 1;
        self.style = saved_style;
        let content = std::mem::replace(&mut self.buf, saved_buf);
        trim_end(&content)
    }

    /// Narrow tables: one `header: value` line per cell, a blank line between rows.
    fn table_as_list(&mut self, rows: &[Vec<TCell>]) {
        let labels: Vec<String> = rows
            .iter()
            .find(|r| r.iter().any(|t| t.header))
            .map(|r| {
                r.iter()
                    .map(|t| crate::wrap::cells_text(&t.content))
                    .collect()
            })
            .unwrap_or_default();
        for row in rows.iter().filter(|r| !r.iter().any(|t| t.header)) {
            if self.stopped() {
                return;
            }
            for (c, cell) in row.iter().enumerate() {
                let label = labels
                    .get(c)
                    .filter(|l| !l.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("col {}", c + 1));
                self.buf.extend(cells_of(&label, bold(), None));
                self.buf.extend(cells_of(": ", Style::default(), None));
                self.buf.extend(cell.content.iter().copied());
                self.flush(false);
            }
            self.want_blank_here();
        }
    }
}

/// Column widths for a table of natural widths `maxw` in `room` columns: natural widths when they
/// fit, else every column capped at an equal share, with the spare columns handed out afterwards.
fn fit_columns(maxw: &[usize], room: usize) -> Vec<usize> {
    if maxw.iter().sum::<usize>() <= room {
        return maxw.to_vec();
    }
    let cap = (room / maxw.len()).max(MIN_COL);
    let mut widths: Vec<usize> = maxw.iter().map(|m| (*m).min(cap)).collect();
    let mut left = room.saturating_sub(widths.iter().sum());
    while left > 0 {
        let mut grew = false;
        for (w, m) in widths.iter_mut().zip(maxw) {
            if left > 0 && *w < *m {
                *w += 1;
                left -= 1;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    widths
}

/// Fills in `line`, `cols` and `segments` of every link and field from where its spans landed.
fn locate_items(
    lines: &[DocLine],
    links: &mut [Link],
    fields: &mut [Field],
    cancel: Option<&AtomicBool>,
) -> Option<()> {
    let link_pos: HashMap<usize, usize> = links.iter().enumerate().map(|(i, l)| (l.n, i)).collect();
    let field_pos: HashMap<usize, usize> = fields
        .iter()
        .enumerate()
        .filter(|(_, f)| f.n > 0)
        .map(|(i, f)| (f.n, i))
        .collect();
    for (li, line) in lines.iter().enumerate() {
        if li.is_multiple_of(256) && cancelled(cancel) {
            return None;
        }
        let mut col = 0;
        for (text, _, r) in &line.spans {
            let w = text_width(text);
            if let Some(r) = r {
                let segments = match r {
                    SpanRef::Link(n) => link_pos.get(n).map(|&i| &mut links[i].segments),
                    SpanRef::Field(n) => field_pos.get(n).map(|&i| &mut fields[i].segments),
                };
                if let Some(segments) = segments {
                    add_segment(segments, li, col..col + w);
                }
            }
            col += w;
        }
    }
    for link in links.iter_mut() {
        if let Some((line, cols)) = link.segments.first().cloned() {
            link.line = line;
            link.cols = cols;
        }
    }
    for field in fields.iter_mut() {
        if let Some((line, cols)) = field.segments.first().cloned() {
            field.line = line;
            field.cols = cols;
        }
    }
    Some(())
}

fn add_segment(segments: &mut Vec<(usize, Range<usize>)>, line: usize, cols: Range<usize>) {
    if let Some((last_line, last)) = segments.last_mut() {
        if *last_line == line && last.end == cols.start {
            last.end = cols.end;
            return;
        }
    }
    segments.push((line, cols));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    /// Cancelling stops a layout that has started: the answer is `None`, where a finished layout
    /// (several seconds for this text) would be `Some`. The text is prepared before the clock
    /// matters, so a slow machine does not make the test race its own setup.
    #[test]
    fn a_plain_text_layout_can_be_cancelled() {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (prepared_tx, prepared_rx) = std::sync::mpsc::channel();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let text = "x".repeat(8 * 1024 * 1024);
            let prepared = PreparedDoc::text(&text);
            let _ = prepared_tx.send(());
            let _ = tx.send(prepared.layout(1, &worker_cancel));
        });
        prepared_rx.recv_timeout(Duration::from_secs(60)).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        cancel.store(true, Ordering::Relaxed);
        assert!(rx.recv_timeout(Duration::from_secs(60)).unwrap().is_none());

        // Already cancelled: the text call gives up without laying anything out.
        let cancelled = AtomicBool::new(true);
        assert!(layout_text_cancellable("short text", 10, &cancelled).is_none());
    }

    #[test]
    fn fit_columns_caps_then_spreads_spare_width() {
        assert_eq!(fit_columns(&[4, 5], 20), vec![4, 5]);
        assert_eq!(fit_columns(&[30, 30], 20), vec![10, 10]);
        assert_eq!(fit_columns(&[30, 4], 20), vec![16, 4]);
    }
}

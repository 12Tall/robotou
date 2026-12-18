//! Key handling of the browser pane: the address bar, link hints, find, text fields, and the
//! page keys. Activation (following links, toggling and submitting fields) lives here too.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::t;
use robotou_core::{is_text_field_key, Ctx, Handled};

use super::page::{apply_line_key, Find, LineEdit, PageTab};
use super::{BrowserPane, Hints};
use crate::layout::{Doc, FieldKind, SpanRef};

/// Letters used for hint codes, home row first.
const HINT_KEYS: &[u8] = b"asdfghjkl";

/// Most digits of a number typed for "go to".
const MAX_DIGITS: usize = 7;

pub(super) fn popup_key(p: &mut BrowserPane, key: KeyEvent, ctx: &mut Ctx) -> Handled {
    if p.active_tab().dropdown.is_open() {
        let action = p.active_tab_mut().dropdown.choice_key(&key);
        p.accept_choice(action);
        Handled::Yes
    } else if p.address.is_some() {
        address_key(p, key, ctx)
    } else if p.hints.is_some() {
        hint_key(p, key, ctx);
        Handled::Yes
    } else if p.active_tab().field_edit.is_some() {
        field_key(p, key, ctx)
    } else if p.active_tab().find.as_ref().is_some_and(|f| f.editing) {
        find_key(p, key)
    } else {
        Handled::No
    }
}

pub(super) fn popup_paste(p: &mut BrowserPane, text: &str) -> Handled {
    if let Some(edit) = p.address.as_mut() {
        insert_text(edit, text);
        p.refresh_address_suggestions();
        return Handled::Yes;
    }
    let i = p.active;
    let tab = &mut p.tabs[i];
    if let Some((n, edit)) = tab.field_edit.as_mut() {
        let n = *n;
        insert_text(edit, text);
        let value = edit.text.clone();
        if let Some(field) = tab
            .doc
            .as_mut()
            .and_then(|doc| doc.fields.iter_mut().find(|field| field.n == n))
        {
            field.value = value;
        }
        return Handled::Yes;
    }
    if let Some(find) = tab.find.as_mut().filter(|find| find.editing) {
        insert_text(&mut find.query, text);
        refresh_matches(find, tab.doc.as_ref());
        show_match(find, &mut tab.scroll);
        return Handled::Yes;
    }
    Handled::No
}

pub(super) fn handle_key(p: &mut BrowserPane, key: KeyEvent, ctx: &mut Ctx) -> Handled {
    page_key(p, key, ctx)
}

fn insert_text(edit: &mut LineEdit, text: &str) {
    for c in text.chars().filter(|c| !c.is_control()) {
        edit.insert(c);
    }
}

fn address_key(p: &mut BrowserPane, key: KeyEvent, ctx: &mut Ctx) -> Handled {
    if key.code == KeyCode::Char(' ') && key.modifiers.contains(KeyModifiers::CONTROL) {
        p.refresh_address_suggestions();
        return Handled::Yes;
    }
    match p.address_suggestions.key(&key) {
        robotou_core::suggest::Action::Accept(candidate) => {
            p.address = Some(LineEdit::with_text(&candidate.value));
            p.address_suggestions.close();
            return Handled::Yes;
        }
        robotou_core::suggest::Action::Consumed => return Handled::Yes,
        robotou_core::suggest::Action::Ignored => {}
    }
    match key.code {
        KeyCode::Esc => p.close_address(),
        KeyCode::Enter => {
            let text = p.address.take().map(|edit| edit.text).unwrap_or_default();
            p.address_suggestions.close();
            p.navigate_text(&text, ctx);
        }
        _ => {
            let used = p
                .address
                .as_mut()
                .is_some_and(|edit| apply_line_key(edit, &key));
            if used {
                p.refresh_address_suggestions();
            }
            return if used || is_text_field_key(&key) {
                Handled::Yes
            } else {
                Handled::No
            };
        }
    }
    Handled::Yes
}

enum HintStep {
    Keep,
    Cancel,
    Pick(SpanRef),
}

fn hint_key(p: &mut BrowserPane, key: KeyEvent, ctx: &mut Ctx) {
    let step = {
        let Some(hints) = p.hints.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Char(c)
                if c.is_ascii_alphabetic() && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                hints.typed.push(c.to_ascii_lowercase());
                let typed = hints.typed.clone();
                let matching: Vec<&(String, SpanRef)> = hints
                    .codes
                    .iter()
                    .filter(|(code, _)| code.starts_with(&typed))
                    .collect();
                match matching.as_slice() {
                    [] => HintStep::Cancel,
                    [(code, item)] if *code == typed => HintStep::Pick(*item),
                    _ => HintStep::Keep,
                }
            }
            KeyCode::Backspace => {
                hints.typed.pop();
                HintStep::Keep
            }
            _ => HintStep::Cancel,
        }
    };
    match step {
        HintStep::Keep => {}
        HintStep::Cancel => p.hints = None,
        HintStep::Pick(item) => {
            p.hints = None;
            p.activate(item, false, ctx);
        }
    }
}

/// Keys while a text field is being edited: the text changes in the document as it is typed.
fn field_key(p: &mut BrowserPane, key: KeyEvent, ctx: &mut Ctx) -> Handled {
    let i = p.active;
    let tab = &mut p.tabs[i];
    let Some((n, edit)) = tab.field_edit.as_mut() else {
        return Handled::No;
    };
    let n = *n;
    match key.code {
        KeyCode::Esc => tab.field_edit = None,
        KeyCode::Enter => {
            tab.field_edit = None;
            p.submit_form(n, None, ctx);
        }
        KeyCode::Tab | KeyCode::BackTab => {
            tab.field_edit = None;
            p.cycle_selection(key.code == KeyCode::Tab);
        }
        _ => {
            if !apply_line_key(edit, &key) {
                return if is_text_field_key(&key) {
                    Handled::Yes
                } else {
                    Handled::No
                };
            }
            let text = edit.text.clone();
            if let Some(field) = tab
                .doc
                .as_mut()
                .and_then(|doc| doc.fields.iter_mut().find(|f| f.n == n))
            {
                field.value = text;
            }
        }
    }
    Handled::Yes
}

fn find_key(p: &mut BrowserPane, key: KeyEvent) -> Handled {
    let i = p.active;
    let tab = &mut p.tabs[i];
    match key.code {
        KeyCode::Esc => tab.find = None,
        KeyCode::Enter => {
            if let Some(find) = tab.find.as_mut() {
                find.editing = false;
            }
        }
        _ => {
            let PageTab {
                find, doc, scroll, ..
            } = tab;
            let used = find.as_mut().is_some_and(|find| {
                if !apply_line_key(&mut find.query, &key) {
                    return false;
                }
                refresh_matches(find, doc.as_ref());
                show_match(find, scroll);
                true
            });
            return if used || is_text_field_key(&key) {
                Handled::Yes
            } else {
                Handled::No
            };
        }
    }
    Handled::Yes
}

/// Finds the lines of `doc` that contain the query (without case), and selects the first one.
pub(super) fn refresh_matches(find: &mut Find, doc: Option<&Doc>) {
    let query = find.query.text.to_lowercase();
    find.matches = match doc {
        Some(doc) if !query.is_empty() => doc
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.text().to_lowercase().contains(&query))
            .map(|(n, _)| n)
            .collect(),
        _ => Vec::new(),
    };
    find.current = 0;
}

/// Scrolls to the match that is shown.
fn show_match(find: &Find, scroll: &mut usize) {
    if let Some(&line) = find.matches.get(find.current) {
        *scroll = line;
    }
}

/// Keys of the page itself, with no text input open.
fn page_key(p: &mut BrowserPane, key: KeyEvent, ctx: &mut Ctx) -> Handled {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    if ctrl && key.code == KeyCode::Char('l') {
        p.focus_address();
        return Handled::Yes;
    }
    if ctrl || alt {
        return Handled::No;
    }
    if !p.pending.is_empty() {
        match key.code {
            KeyCode::Char(c) if c.is_ascii_digit() => {
                if p.pending.len() < MAX_DIGITS {
                    p.pending.push(c);
                }
                return Handled::Yes;
            }
            KeyCode::Enter => {
                let number = std::mem::take(&mut p.pending);
                go_to_number(p, &number, ctx);
                return Handled::Yes;
            }
            _ => p.pending.clear(),
        }
    }
    let page = p.page_height.saturating_sub(1).max(1) as isize;
    match key.code {
        KeyCode::Char(c @ '0'..='9') => {
            p.pending.push(c);
        }
        KeyCode::Char(c) if shift_digit(c).is_some() => {
            let n = shift_digit(c).unwrap_or(0);
            match p.active_tab().doc.as_ref().and_then(|d| d.link(n)) {
                Some(link) => {
                    let url = link.href.clone();
                    p.open_tab(url, true);
                }
                None => ctx.notify(t!("no link [{n}] on this page", n)),
            }
        }
        KeyCode::Up | KeyCode::Char('k') => p.scroll_by(-1),
        KeyCode::Down | KeyCode::Char('j') => p.scroll_by(1),
        KeyCode::PageUp => p.scroll_by(-page),
        KeyCode::PageDown => p.scroll_by(page),
        KeyCode::Char(' ') if p.selected_is_control() => {
            if let Some(item) = p.active_tab().selected {
                p.activate(item, false, ctx);
            }
        }
        KeyCode::Char(' ') => p.scroll_by(if shift { -page } else { page }),
        KeyCode::Home | KeyCode::Char('g') => p.set_scroll(0),
        KeyCode::End | KeyCode::Char('G') => {
            let end = p.max_scroll();
            p.set_scroll(end);
        }
        KeyCode::Left | KeyCode::Right if p.selected_is(FieldKind::Radio) => {
            p.step_radio(key.code == KeyCode::Right)
        }
        KeyCode::Left if p.selected_is(FieldKind::Select) => p.step_select(-1),
        KeyCode::Right if p.selected_is(FieldKind::Select) => p.step_select(1),
        KeyCode::Left | KeyCode::Char('h') => p.hscroll_by(-1),
        KeyCode::Right | KeyCode::Char('l') => p.hscroll_by(1),
        KeyCode::Tab => p.cycle_selection(true),
        KeyCode::BackTab => p.cycle_selection(false),
        KeyCode::Enter => {
            if let Some(item) = p.active_tab().selected {
                p.activate(item, false, ctx);
            }
        }
        KeyCode::Char('f') => p.start_hints(ctx),
        KeyCode::Char('t') => {
            let home = p.home_url();
            p.open_tab(home, false);
        }
        KeyCode::Char('x') => {
            let i = p.active;
            p.close_tab(i);
        }
        KeyCode::Char('[') => p.step_tab(-1),
        KeyCode::Char(']') => p.step_tab(1),
        KeyCode::Char('b') | KeyCode::Backspace => p.go(-1, ctx),
        KeyCode::Char('B') => p.go(1, ctx),
        KeyCode::Char('r') => p.reload(),
        KeyCode::Char('y') => p.copy_url(ctx),
        KeyCode::Char('s') => p.save_body(ctx),
        KeyCode::Char('o') => p.focus_address(),
        KeyCode::Char('/') => {
            let tab = p.active_tab_mut();
            tab.find = Some(Find {
                query: LineEdit::default(),
                editing: true,
                matches: Vec::new(),
                current: 0,
            });
        }
        KeyCode::Char('n') => find_step(p, 1),
        KeyCode::Char('N') => find_step(p, -1),
        KeyCode::Esc if p.active_tab().find.is_some() => p.active_tab_mut().find = None,
        _ => return Handled::No,
    }
    Handled::Yes
}

/// The number a Shift+digit key types on a US keyboard (`!` is 1 … `(` is 9).
fn shift_digit(c: char) -> Option<usize> {
    "!@#$%^&*(".find(c).map(|i| i + 1)
}

fn find_step(p: &mut BrowserPane, delta: isize) {
    let i = p.active;
    let tab = &mut p.tabs[i];
    let PageTab { find, scroll, .. } = tab;
    let Some(find) = find.as_mut() else {
        return;
    };
    if find.matches.is_empty() {
        return;
    }
    let count = find.matches.len() as isize;
    find.current = (find.current as isize + delta).rem_euclid(count) as usize;
    show_match(find, scroll);
}

fn go_to_number(p: &mut BrowserPane, number: &str, ctx: &mut Ctx) {
    let Ok(n) = number.parse::<usize>() else {
        return;
    };
    let item = p
        .active_tab()
        .doc
        .as_ref()
        .and_then(|doc| item_numbered(doc, n));
    match item {
        Some(item) => p.activate(item, false, ctx),
        None => ctx.notify(t!("no link or field [{n}] on this page", n)),
    }
}

/// The link or field with number `n`.
pub(super) fn item_numbered(doc: &Doc, n: usize) -> Option<SpanRef> {
    if doc.link(n).is_some() {
        Some(SpanRef::Link(n))
    } else if doc.field(n).is_some() {
        Some(SpanRef::Field(n))
    } else {
        None
    }
}

/// Position of a link or field: its first line and column.
pub(super) fn item_position(doc: &Doc, item: SpanRef) -> Option<(usize, usize)> {
    match item {
        SpanRef::Link(n) => doc.link(n).map(|l| (l.line, l.cols.start)),
        SpanRef::Field(n) => doc.field(n).map(|f| (f.line, f.cols.start)),
    }
}

/// The links and fields whose first line is in `scroll..scroll + height`, in reading order.
pub(super) fn visible_items(doc: &Doc, scroll: usize, height: usize) -> Vec<SpanRef> {
    let visible = |line: usize| line >= scroll && line < scroll + height;
    let mut items: Vec<(usize, usize, SpanRef)> = doc
        .links
        .iter()
        .filter(|l| visible(l.line))
        .map(|l| (l.line, l.cols.start, SpanRef::Link(l.n)))
        .collect();
    items.extend(
        doc.fields
            .iter()
            .filter(|f| f.n != 0 && visible(f.line))
            .map(|f| (f.line, f.cols.start, SpanRef::Field(f.n))),
    );
    items.sort_by_key(|(line, col, _)| (*line, *col));
    items.into_iter().map(|(_, _, item)| item).collect()
}

/// Hint codes for `count` items: single letters up to nine, then two letters.
pub(super) fn hint_codes(count: usize) -> Vec<String> {
    if count <= HINT_KEYS.len() {
        return HINT_KEYS[..count]
            .iter()
            .map(|&b| (b as char).to_string())
            .collect();
    }
    HINT_KEYS
        .iter()
        .flat_map(|&a| {
            HINT_KEYS
                .iter()
                .map(move |&b| format!("{}{}", a as char, b as char))
        })
        .take(count)
        .collect()
}

impl BrowserPane {
    /// Sets the scroll position of the active tab, kept within the page.
    pub(super) fn set_scroll(&mut self, line: usize) {
        let max = self.max_scroll();
        self.active_tab_mut().scroll = line.min(max);
    }

    pub(super) fn scroll_by(&mut self, delta: isize) {
        let current = self.active_tab().scroll as isize;
        self.set_scroll((current + delta).max(0) as usize);
    }

    pub(super) fn max_scroll(&self) -> usize {
        let lines = self.active_tab().doc.as_ref().map_or(0, |d| d.lines.len());
        lines.saturating_sub(self.page_height)
    }

    pub(super) fn hscroll_by(&mut self, delta: isize) {
        let max = self.max_hscroll() as isize;
        let tab = self.active_tab_mut();
        let next = (tab.hscroll as isize + delta * super::HSCROLL_STEP as isize).clamp(0, max);
        tab.hscroll = next as usize;
    }

    /// How far the widest line sticks out past the page.
    pub(super) fn max_hscroll(&self) -> usize {
        let Some(doc) = self.active_tab().doc.as_ref() else {
            return 0;
        };
        let widest = doc
            .lines
            .iter()
            .map(|line| unicode_width::UnicodeWidthStr::width(line.text().as_str()))
            .max()
            .unwrap_or(0);
        widest.saturating_sub(usize::from(self.page_width))
    }

    /// Tab / Shift+Tab: selects the next or previous link or field on screen.
    pub(super) fn cycle_selection(&mut self, forward: bool) {
        let height = self.page_height.max(1);
        let scroll = self.active_tab().scroll;
        let Some(doc) = self.active_tab().doc.as_ref() else {
            return;
        };
        let items = visible_items(doc, scroll, height);
        if items.is_empty() {
            return;
        }
        let current = self
            .active_tab()
            .selected
            .and_then(|sel| items.iter().position(|item| *item == sel));
        let count = items.len();
        let next = match (current, forward) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(i), true) => (i + 1) % count,
            (Some(i), false) => (i + count - 1) % count,
        };
        self.active_tab_mut().selected = Some(items[next]);
    }

    /// Follows a link, or acts on a field: a text field starts editing, a checkbox or radio is
    /// set, a select moves to its next option, a submit button submits. `background` opens a
    /// link in a background tab instead.
    pub(super) fn activate(&mut self, item: SpanRef, background: bool, ctx: &mut Ctx) {
        self.active_tab_mut().selected = Some(item);
        match item {
            SpanRef::Link(n) => {
                let Some(url) = self
                    .active_tab()
                    .doc
                    .as_ref()
                    .and_then(|d| d.link(n))
                    .map(|l| l.href.clone())
                else {
                    return;
                };
                if background {
                    self.open_tab(url, true);
                } else {
                    self.follow(url);
                }
            }
            SpanRef::Field(n) => {
                let Some((kind, value)) = self
                    .active_tab()
                    .doc
                    .as_ref()
                    .and_then(|d| d.field(n))
                    .map(|f| (f.kind, f.value.clone()))
                else {
                    return;
                };
                match kind {
                    FieldKind::Text | FieldKind::Password | FieldKind::Textarea => {
                        self.active_tab_mut().field_edit = Some((n, LineEdit::with_text(&value)));
                    }
                    FieldKind::Checkbox => {
                        if let Some(field) = self.field_mut(n) {
                            field.checked = !field.checked;
                        }
                    }
                    FieldKind::Radio => self.select_radio(n),
                    FieldKind::Select => {
                        let tab = self.active_tab_mut();
                        if let Some(field) = tab
                            .doc
                            .as_ref()
                            .and_then(|d| d.field(n))
                            .filter(|f| !f.disabled)
                        {
                            tab.dropdown.choices(
                                field.options.iter().enumerate().map(|(i, o)| {
                                    robotou_core::suggest::Candidate {
                                        value: i.to_string(),
                                        label: o.label.clone(),
                                        folder: false,
                                    }
                                }),
                                field.selected,
                            );
                        }
                    }
                    FieldKind::Submit => self.submit_form(n, Some(n), ctx),
                    FieldKind::Button | FieldKind::Hidden => {}
                }
            }
        }
    }

    /// True when the selected item is a field of `kind`.
    pub(super) fn selected_is(&self, kind: FieldKind) -> bool {
        match self.active_tab().selected {
            Some(SpanRef::Field(n)) => self
                .active_tab()
                .doc
                .as_ref()
                .and_then(|d| d.field(n))
                .is_some_and(|f| f.kind == kind),
            _ => false,
        }
    }

    /// True when Space acts on the selected item: checkboxes, radios, selects and submit buttons.
    pub(super) fn selected_is_control(&self) -> bool {
        [
            FieldKind::Checkbox,
            FieldKind::Radio,
            FieldKind::Select,
            FieldKind::Submit,
        ]
        .into_iter()
        .any(|kind| self.selected_is(kind))
    }

    /// Moves the selected select field to the option `delta` places away, wrapping around.
    pub(super) fn step_select(&mut self, delta: isize) {
        let Some(SpanRef::Field(n)) = self.active_tab().selected else {
            return;
        };
        if let Some(field) = self.field_mut(n).filter(|f| !f.disabled) {
            let count = field.options.len() as isize;
            if count > 0 {
                field.selected = (field.selected as isize + delta).rem_euclid(count) as usize;
            }
        }
    }

    pub(super) fn accept_choice(&mut self, action: robotou_core::suggest::Action) {
        let robotou_core::suggest::Action::Accept(c) = action else {
            return;
        };
        let Some(SpanRef::Field(n)) = self.active_tab().selected else {
            return;
        };
        if let Some(field) = self
            .field_mut(n)
            .filter(|f| f.kind == FieldKind::Select && !f.disabled)
        {
            if let Ok(i) = c.value.parse::<usize>() {
                if i < field.options.len() {
                    field.selected = i;
                }
            }
        }
    }

    fn step_radio(&mut self, forward: bool) {
        let tab = self.active_tab();
        let (Some(doc), Some(SpanRef::Field(n))) = (&tab.doc, tab.selected) else {
            return;
        };
        let Some(current) = doc.field(n) else { return };
        if current.name.as_deref().is_none_or(str::is_empty) {
            return;
        }
        let group: Vec<_> = doc
            .fields
            .iter()
            .filter(|f| {
                f.kind == FieldKind::Radio
                    && !f.disabled
                    && f.form == current.form
                    && f.name == current.name
            })
            .map(|f| (f.n, f.line))
            .collect();
        let Some(at) = group.iter().position(|&(id, _)| id == n) else {
            return;
        };
        let (next, line) = group[(at + if forward { 1 } else { group.len() - 1 }) % group.len()];
        if line < tab.scroll || line >= tab.scroll + self.page_height {
            self.set_scroll(line);
        }
        self.active_tab_mut().selected = Some(SpanRef::Field(next));
        self.select_radio(next);
    }

    fn field_mut(&mut self, n: usize) -> Option<&mut crate::layout::Field> {
        self.active_tab_mut()
            .doc
            .as_mut()?
            .fields
            .iter_mut()
            .find(|f| f.n == n)
    }

    /// Checks the radio button `n` and unchecks the others of its group (same form and name).
    fn select_radio(&mut self, n: usize) {
        let Some(doc) = self.active_tab_mut().doc.as_mut() else {
            return;
        };
        let Some((form, name)) = doc
            .field(n)
            .filter(|f| !f.disabled)
            .map(|f| (f.form, f.name.clone()))
        else {
            return;
        };
        for field in doc.fields.iter_mut().filter(|f| {
            f.kind == FieldKind::Radio
                && f.form == form
                && (f.n == n || (name.as_deref().is_some_and(|s| !s.is_empty()) && f.name == name))
        }) {
            field.checked = field.n == n;
        }
    }

    /// Submits the form of field `field_n`; `submitter` is the submit button used, if any.
    pub(super) fn submit_form(&mut self, field_n: usize, submitter: Option<usize>, ctx: &mut Ctx) {
        let request = {
            let Some(doc) = self.active_tab().doc.as_ref() else {
                return;
            };
            let Some(field) = doc.field(field_n) else {
                return;
            };
            let Some(index) = field.form else {
                ctx.notify(t!("that field is not in a form"));
                return;
            };
            let Some(form) = doc.forms.get(index) else {
                return;
            };
            form.submission(&doc.fields, submitter)
        };
        self.navigate(request);
    }

    fn start_hints(&mut self, ctx: &mut Ctx) {
        let height = self.page_height.max(1);
        let scroll = self.active_tab().scroll;
        let Some(doc) = self.active_tab().doc.as_ref() else {
            return;
        };
        let items = visible_items(doc, scroll, height);
        if items.is_empty() {
            ctx.notify(t!("no links or fields on screen"));
            return;
        }
        let codes = hint_codes(items.len());
        self.hints = Some(Hints {
            codes: codes.into_iter().zip(items).collect(),
            typed: String::new(),
        });
    }
}

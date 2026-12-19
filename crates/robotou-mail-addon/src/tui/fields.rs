//! Typed fields for the mail tab's forms: the account form and the message being written. A
//! field is one line, or several (the body), with a cursor; a secret field is drawn as dots and
//! wiped when dropped.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use robotou_mail::contacts::Snapshot;
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;
use zeroize::Zeroizing;

use robotou_core::i18n::{pad, tr};
use robotou_core::suggest::{Action as SuggestAction, Candidate, SuggestionList};

/// Text being typed, with a cursor (a char index).
#[derive(Default)]
pub struct Field {
    pub text: Zeroizing<String>,
    cursor: usize,
    pub multiline: bool,
    pub secret: bool,
    path: bool,
    many_paths: bool,
    accepted_folder: bool,
    address: bool,
    values: Vec<Candidate>,
    contacts: Option<Arc<Snapshot>>,
    pub suggestions: Box<SuggestionList>,
}

impl Field {
    pub fn line(text: &str) -> Self {
        Self {
            text: Zeroizing::new(text.to_string()),
            cursor: text.chars().count(),
            ..Self::default()
        }
    }

    pub fn secret() -> Self {
        Self {
            secret: true,
            ..Self::default()
        }
    }

    pub fn path(text: &str) -> Self {
        let mut field = Self::line(text);
        field.path = true;
        field
    }

    pub fn paths(text: &str) -> Self {
        let mut field = Self::path(text);
        field.many_paths = true;
        field.suggestions.allow_file_marks();
        field
    }

    fn has_values(&self) -> bool {
        self.contacts.is_some() || !self.values.is_empty()
    }

    pub fn set_contacts(&mut self, contacts: Option<Arc<Snapshot>>) {
        if self.secret
            || self
                .contacts
                .as_ref()
                .zip(contacts.as_ref())
                .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
        {
            return;
        }
        self.address = true;
        self.values.clear();
        let first = self.contacts.is_none();
        self.contacts = contacts;
        if self.contacts.is_none() {
            self.suggestions.close();
        } else if self.suggestions.is_open() || (first && !self.typed_value().is_empty()) {
            self.update_values(!first);
        }
    }

    pub fn set_values(&mut self, values: impl IntoIterator<Item = String>, address: bool) {
        if self.secret {
            self.values.clear();
            self.suggestions.close();
            return;
        }
        let values: Vec<Candidate> = values
            .into_iter()
            .map(|value| Candidate {
                label: value.clone(),
                value,
                folder: false,
            })
            .collect();
        if self.address == address && self.values == values {
            return;
        }
        self.address = address;
        self.values = values;
        if self.suggestions.is_open() || !self.typed_value().is_empty() {
            self.refresh_values();
        }
    }

    pub fn lines(text: &str) -> Self {
        Self {
            multiline: true,
            ..Self::line(text)
        }
    }

    pub fn set(&mut self, text: &str) {
        self.text = Zeroizing::new(text.to_string());
        self.cursor = text.chars().count();
        if self.has_values() {
            self.refresh_values();
        }
    }

    pub fn take_accepted_folder(&mut self) -> bool {
        std::mem::take(&mut self.accepted_folder)
    }

    /// Puts the cursor at the start (a reply's body is written above the quote).
    pub fn home(&mut self) {
        self.cursor = 0;
    }

    fn byte(&self, at: usize) -> usize {
        self.text
            .char_indices()
            .nth(at)
            .map_or(self.text.len(), |(i, _)| i)
    }

    fn len(&self) -> usize {
        self.text.chars().count()
    }

    fn insert(&mut self, s: &str) {
        let at = self.byte(self.cursor);
        self.text.insert_str(at, s);
        self.cursor += s.chars().count();
    }

    /// The cursor's line and column (chars).
    fn row_col(&self) -> (usize, usize) {
        let before: String = self.text.chars().take(self.cursor).collect();
        let row = before.matches('\n').count();
        let col = before.rsplit('\n').next().unwrap_or("").chars().count();
        (row, col)
    }

    /// The char index of `col` on line `row` (clamped to the line).
    fn index_of(&self, row: usize, col: usize) -> usize {
        let mut index = 0;
        for (r, line) in self.text.split('\n').enumerate() {
            let n = line.chars().count();
            if r == row {
                return index + col.min(n);
            }
            index += n + 1;
        }
        self.len()
    }

    /// Pastes `text`: one line in a one-line field (a pasted address often ends in a newline).
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if self.multiline {
            self.insert(&text);
        } else {
            let line = text.trim_end_matches('\n').replace('\n', " ");
            self.insert(&line);
        }
        if self.path {
            self.refresh_path(false);
        } else if self.has_values() {
            self.refresh_values();
        }
    }

    fn value_range(&self) -> (usize, usize) {
        if !self.address {
            return (0, self.len());
        }
        let chars: Vec<char> = self.text.chars().collect();
        let (mut start, mut end) = (0, chars.len());
        let mut quoted = false;
        for (i, c) in chars.iter().enumerate() {
            match c {
                '"' => quoted = !quoted,
                ',' | ';' if !quoted && i < self.cursor => start = i + 1,
                ',' | ';' if !quoted => {
                    end = i;
                    break;
                }
                _ => {}
            }
        }
        let start = start
            + chars[start..end]
                .iter()
                .take_while(|c| c.is_whitespace())
                .count();
        let end = end
            - chars[start..end]
                .iter()
                .rev()
                .take_while(|c| c.is_whitespace())
                .count();
        (start.min(end), end)
    }

    fn typed_value(&self) -> String {
        let (start, end) = self.value_range();
        self.text.chars().skip(start).take(end - start).collect()
    }

    fn accept_value(&mut self, value: &str) {
        let (start, end) = self.value_range();
        let (a, b) = (self.byte(start), self.byte(end));
        self.text.replace_range(a..b, value);
        self.cursor = start + value.chars().count();
    }

    fn refresh_values(&mut self) {
        self.update_values(false);
    }

    fn update_values(&mut self, refreshing: bool) {
        if self.secret || !self.has_values() {
            self.suggestions.close();
            return;
        }
        let typed = self.typed_value();
        if let Some(book) = &self.contacts {
            let candidates = book
                .matches(&typed)
                .take(6)
                .map(|c| Candidate {
                    label: super::contacts::label(c),
                    value: c.address.clone(),
                    folder: false,
                })
                .collect();
            self.suggestions
                .ranked_values(&typed, candidates, refreshing);
        } else {
            self.suggestions.values(&typed, self.values.clone());
        }
    }

    /// Edits for a key; false for keys it does not take (Enter in a one-line field, Tab, …).
    pub fn key(&mut self, key: &KeyEvent) -> bool {
        self.accepted_folder = false;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let old_value = self.has_values().then(|| self.typed_value());
        if !self.secret && self.has_values() {
            if key.code == KeyCode::Char(' ') && ctrl {
                self.refresh_values();
                return true;
            }
            match self.suggestions.key(key) {
                SuggestAction::Accept(candidate) => {
                    self.accept_value(&candidate.value);
                    return true;
                }
                SuggestAction::Consumed => return true,
                SuggestAction::Ignored => {}
            }
        }
        if self.path {
            if key.code == KeyCode::Char(' ')
                && ctrl
                && (!self.many_paths || !self.suggestions.is_open())
            {
                self.refresh_path(false);
                return true;
            }
            match self.suggestions.key(key) {
                SuggestAction::Accept(candidate) => {
                    self.set(&candidate.value);
                    self.accepted_folder = candidate.folder;
                    if candidate.folder {
                        self.refresh_path(true);
                    }
                    return true;
                }
                SuggestAction::Consumed => return true,
                SuggestAction::Ignored => {}
            }
        }
        let mut edited = false;
        match key.code {
            KeyCode::Char('u') if ctrl => {
                // The text before the cursor, on this line.
                let (row, _) = self.row_col();
                let start = self.index_of(row, 0);
                let (a, b) = (self.byte(start), self.byte(self.cursor));
                self.text.replace_range(a..b, "");
                self.cursor = start;
                edited = true;
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.insert(&c.to_string());
                edited = true;
            }
            KeyCode::Enter if self.multiline && !ctrl => {
                self.insert("\n");
                edited = true;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                let (a, b) = (self.byte(self.cursor - 1), self.byte(self.cursor));
                self.text.replace_range(a..b, "");
                self.cursor -= 1;
                edited = true;
            }
            KeyCode::Backspace => {}
            KeyCode::Delete if self.cursor < self.len() => {
                let (a, b) = (self.byte(self.cursor), self.byte(self.cursor + 1));
                self.text.replace_range(a..b, "");
                edited = true;
            }
            KeyCode::Delete => {}
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.len()),
            KeyCode::Home => {
                let (row, _) = self.row_col();
                self.cursor = self.index_of(row, 0);
            }
            KeyCode::End => {
                let (row, _) = self.row_col();
                self.cursor = self.index_of(row, usize::MAX);
            }
            KeyCode::Up if self.multiline => {
                let (row, col) = self.row_col();
                if row == 0 {
                    return false;
                }
                self.cursor = self.index_of(row - 1, col);
            }
            KeyCode::Down if self.multiline => {
                let (row, col) = self.row_col();
                if row + 1 >= self.text.split('\n').count() {
                    return false;
                }
                self.cursor = self.index_of(row + 1, col);
            }
            _ => return false,
        }
        let value_changed = old_value.is_some_and(|value| value != self.typed_value());
        if edited && self.path {
            self.refresh_path(false);
        } else if self.has_values() && (edited || value_changed) {
            self.refresh_values();
        }
        true
    }

    fn refresh_path(&mut self, after_folder: bool) {
        if self.secret || !self.path {
            return;
        }
        let cwd = std::env::current_dir().unwrap_or_default();
        if after_folder {
            self.suggestions.path_after_folder(&self.text, &cwd, false);
        } else {
            self.suggestions.path(&self.text, &cwd, false);
        }
    }

    pub fn poll_suggestions(&mut self) -> bool {
        self.path && !self.secret && self.suggestions.poll(&self.text)
    }

    pub fn suggestion_mouse(&mut self, ev: &MouseEvent) -> bool {
        match self.suggestions.mouse(ev) {
            SuggestAction::Accept(candidate) if self.path => {
                self.set(&candidate.value);
                if candidate.folder {
                    self.refresh_path(true);
                } else {
                    self.suggestions.close();
                }
                true
            }
            SuggestAction::Accept(candidate) => {
                self.accept_value(&candidate.value);
                true
            }
            SuggestAction::Consumed => true,
            SuggestAction::Ignored => false,
        }
    }

    /// The text as shown: dots for a secret.
    fn shown(&self) -> String {
        if self.secret {
            "•".repeat(self.len())
        } else {
            self.text.to_string()
        }
    }

    /// The field's lines, with the cursor drawn when `focused`.
    pub fn draw(&self, focused: bool) -> Vec<Line<'static>> {
        let shown = self.shown();
        let cursor_style = robotou_core::caret::on(Style::default());
        let (row, col) = self.row_col();
        shown
            .split('\n')
            .enumerate()
            .map(|(r, line)| {
                if !focused || r != row {
                    return Line::raw(line.to_string());
                }
                let before: String = line.chars().take(col).collect();
                // Not a space: wrapping drops those at the end of a row.
                let at = match line.chars().nth(col) {
                    Some(c) if !c.is_whitespace() => Span::styled(c.to_string(), cursor_style),
                    _ => robotou_core::caret::bar(Style::default()),
                };
                let after: String = line.chars().skip(col + 1).collect();
                Line::from(vec![Span::raw(before), at, Span::raw(after)])
            })
            .collect()
    }
}

/// A field of a form: its label and what is typed, or a choice among options.
pub struct FormField {
    pub label: &'static str,
    pub value: Value,
    /// Shown dim after the value: what the field is for.
    pub note: String,
    pub hidden: bool,
}

pub enum Value {
    Text(Field),
    Choice {
        options: Vec<&'static str>,
        at: usize,
    },
}

impl FormField {
    pub fn text(label: &'static str, field: Field) -> Self {
        Self {
            label,
            value: Value::Text(field),
            note: String::new(),
            hidden: false,
        }
    }

    pub fn choice(label: &'static str, options: Vec<&'static str>, at: usize) -> Self {
        Self {
            label,
            value: Value::Choice { options, at },
            note: String::new(),
            hidden: false,
        }
    }

    pub fn as_text(&self) -> &str {
        match &self.value {
            Value::Text(f) => f.text.as_str(),
            Value::Choice { options, at } => options[*at],
        }
    }
}

/// Fields one under another; Tab and Shift+Tab (or ↑↓ outside a multi-line field) move between
/// them, ←→ change a choice.
#[derive(Default)]
pub struct Form {
    pub fields: Vec<FormField>,
    pub focus: usize,
}

impl Form {
    pub fn get(&self, label: &str) -> &str {
        self.fields
            .iter()
            .find(|f| f.label == label)
            .map_or("", FormField::as_text)
    }

    pub fn field_mut(&mut self, label: &str) -> Option<&mut FormField> {
        self.fields.iter_mut().find(|f| f.label == label)
    }

    pub fn set(&mut self, label: &str, text: &str) {
        if let Some(FormField {
            value: Value::Text(f),
            ..
        }) = self.field_mut(label)
        {
            f.set(text);
        }
    }

    pub fn set_values(
        &mut self,
        label: &str,
        values: impl IntoIterator<Item = String>,
        addresses: bool,
    ) {
        if let Some(FormField {
            value: Value::Text(field),
            ..
        }) = self.field_mut(label)
        {
            field.set_values(values, addresses);
        }
    }

    pub fn choose(&mut self, label: &str, option: &str) {
        if let Some(FormField {
            value: Value::Choice { options, at },
            ..
        }) = self.field_mut(label)
        {
            if let Some(i) = options.iter().position(|o| *o == option) {
                *at = i;
            }
        }
    }

    pub fn focused_text_mut(&mut self) -> Option<&mut Field> {
        match &mut self.fields.get_mut(self.focus)?.value {
            Value::Text(field) => Some(field),
            Value::Choice { .. } => None,
        }
    }

    pub fn focused_label(&self) -> &'static str {
        self.fields.get(self.focus).map_or("", |f| f.label)
    }

    pub fn focused_suggestions_open(&self) -> bool {
        matches!(
            self.fields.get(self.focus).map(|field| &field.value),
            Some(Value::Text(field)) if field.suggestions.is_open()
        )
    }

    fn step(&mut self, forward: bool) {
        if let Some(Value::Text(field)) = self.fields.get_mut(self.focus).map(|f| &mut f.value) {
            field.suggestions.close();
        }
        let n = self.fields.len();
        for _ in 0..n {
            self.focus = if forward {
                (self.focus + 1) % n
            } else {
                (self.focus + n - 1) % n
            };
            if !self.fields[self.focus].hidden {
                return;
            }
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(FormField {
            value: Value::Text(f),
            ..
        }) = self.fields.get_mut(self.focus)
        {
            f.paste(text);
        }
    }

    /// Edits for a key; false for keys the form does not take (Enter on a one-line field, Esc).
    pub fn key(&mut self, key: &KeyEvent) -> bool {
        let key = &robotou_core::suggest::form_key(*key);
        let Some(field) = self.fields.get_mut(self.focus) else {
            return false;
        };
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                if let Value::Text(text) = &mut field.value {
                    if text.key(key) {
                        return true;
                    }
                }
                self.step(key.code == KeyCode::Tab);
                return true;
            }
            _ => {}
        }
        match &mut field.value {
            Value::Text(f) => {
                if f.key(key) {
                    return true;
                }
                match key.code {
                    KeyCode::Up => self.step(false),
                    KeyCode::Down => self.step(true),
                    _ => return false,
                }
                true
            }
            Value::Choice { options, at } => {
                match key.code {
                    KeyCode::Left => *at = (*at + options.len() - 1) % options.len(),
                    KeyCode::Right => *at = (*at + 1) % options.len(),
                    // Arrows move and check a radio. Space on an already
                    // checked radio must never silently change the protocol.
                    KeyCode::Char(' ') => {}
                    KeyCode::Up => self.step(false),
                    KeyCode::Down => self.step(true),
                    _ => return false,
                }
                true
            }
        }
    }

    /// The account fields are single-line. Derive hit targets from their
    /// actual translated spans rather than a second set of label widths.
    pub fn account_rows(
        &self,
        lines: &mut Vec<Line<'static>>,
        header: usize,
        area: ratatui::layout::Rect,
        origin: (u16, u16),
    ) -> Vec<(ratatui::layout::Rect, usize, usize)> {
        let mut hits = vec![];
        let focus = header
            + self
                .fields
                .iter()
                .take(self.focus)
                .filter(|f| !f.hidden)
                .count();
        let skip = (focus + 1)
            .saturating_sub(usize::from(area.height))
            .min(lines.len());
        for (row, (i, field)) in self
            .fields
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.hidden)
            .enumerate()
        {
            let Value::Choice { options, .. } = &field.value else {
                continue;
            };
            let Some(y) = (row + header)
                .checked_sub(skip)
                .filter(|&y| y < usize::from(area.height))
            else {
                continue;
            };
            let Some(line) = lines.get(row + header) else {
                continue;
            };
            let mut x = line.spans[0].width();
            for (j, s) in line.spans.iter().skip(1).take(options.len()).enumerate() {
                let end = x + s.width();
                if end <= usize::from(area.width) {
                    hits.push((
                        ratatui::layout::Rect::new(
                            area.x - origin.0 + x as u16,
                            area.y - origin.1 + y as u16,
                            s.width() as u16,
                            1,
                        ),
                        i,
                        j,
                    ));
                }
                x = end;
            }
        }
        lines.drain(..skip);
        hits
    }

    pub fn radio(&mut self, i: usize, j: usize) {
        if let Some(FormField {
            value: Value::Choice { options, at },
            hidden: false,
            ..
        }) = self.fields.get_mut(i)
        {
            if j < options.len() {
                *at = j;
                if let Some(f) = self.focused_text_mut() {
                    f.suggestions.close();
                }
                self.focus = i;
            }
        }
    }

    /// The form's lines: labels in a column, the focused one bold.
    pub fn draw(&self) -> Vec<Line<'static>> {
        let width = self
            .fields
            .iter()
            .filter(|f| !f.hidden)
            .map(|f| tr(f.label).width())
            .max()
            .unwrap_or(0);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(Color::DarkGray);
        let mut out = Vec::new();
        for (i, f) in self.fields.iter().enumerate() {
            if f.hidden {
                continue;
            }
            let focused = i == self.focus;
            let label = Span::styled(
                format!("{} ", pad(tr(f.label), width)),
                if focused { bold } else { dim },
            );
            let note = (!f.note.is_empty()).then(|| Span::styled(format!("  {}", f.note), dim));
            match &f.value {
                Value::Choice { options, at } => {
                    let mut spans = vec![label];
                    for (j, o) in options.iter().enumerate() {
                        let text = format!(" {}{} ", if j == *at { "●" } else { "○" }, tr(o));
                        spans.push(if j == *at {
                            Span::styled(text, Style::default().add_modifier(Modifier::REVERSED))
                        } else {
                            Span::raw(text)
                        });
                    }
                    spans.extend(note);
                    out.push(Line::from(spans));
                }
                Value::Text(field) if field.multiline => {
                    let mut head = vec![label];
                    head.extend(note);
                    out.push(Line::from(head));
                    out.extend(field.draw(focused));
                }
                Value::Text(field) => {
                    let mut lines = field.draw(focused);
                    let mut spans = vec![label];
                    spans.extend(lines.remove(0).spans);
                    spans.extend(note);
                    out.push(Line::from(spans));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(f: &mut Field, code: KeyCode) {
        f.key(&KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[test]
    fn a_field_edits_at_its_cursor_across_lines() {
        let mut f = Field::lines("ab\ncd");
        press(&mut f, KeyCode::Up);
        press(&mut f, KeyCode::Left);
        press(&mut f, KeyCode::Char('X'));
        assert_eq!(f.text.as_str(), "aXb\ncd");
        press(&mut f, KeyCode::End);
        press(&mut f, KeyCode::Enter);
        press(&mut f, KeyCode::Char('é'));
        assert_eq!(f.text.as_str(), "aXb\né\ncd");
        press(&mut f, KeyCode::Backspace);
        press(&mut f, KeyCode::Backspace);
        press(&mut f, KeyCode::Down);
        // Down keeps the column, within the shorter line: at the end of "cd".
        press(&mut f, KeyCode::Delete);
        assert_eq!(f.text.as_str(), "aXb\ncd");
        press(&mut f, KeyCode::Left);
        press(&mut f, KeyCode::Delete);
        assert_eq!(f.text.as_str(), "aXb\nc");
        let mut line = Field::line("x");
        assert!(!line.key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
        line.paste("a@b.c\n");
        assert_eq!(line.text.as_str(), "xa@b.c");
    }

    #[test]
    fn an_attachment_path_field_uses_suggestions_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("message.txt");
        std::fs::write(&file, "").unwrap();
        let mut field = Field::path("");
        for c in dir.path().join("mess").display().to_string().chars() {
            press(&mut field, KeyCode::Char(c));
        }
        let start = std::time::Instant::now();
        while !field.poll_suggestions() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(field.suggestions.is_open());
        press(&mut field, KeyCode::Tab);
        assert_eq!(field.text.as_str(), file.display().to_string());
        assert!(!field.suggestions.is_open());
    }

    #[test]
    fn secret_fields_never_open_the_shared_suggestion_list() {
        let mut field = Field::secret();
        field.set_values(["must-not-be-kept".to_string()], false);
        field.key(&KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
        assert!(field.values.is_empty());
        assert!(!field.suggestions.is_open());
        assert!(!field.poll_suggestions());
    }

    #[test]
    fn an_address_field_completes_only_the_address_at_the_cursor() {
        let mut field = Field::line("first@example.com, bo, last@example.com");
        field.set_values(["Bob <bob@example.com>".to_string()], true);
        field.cursor = "first@example.com, bo".chars().count();
        field.refresh_values();
        press(&mut field, KeyCode::Tab);
        assert_eq!(
            field.text.as_str(),
            "first@example.com, Bob <bob@example.com>, last@example.com"
        );
    }

    #[test]
    fn pasted_text_and_cursor_moves_refresh_address_suggestions() {
        let mut field = Field::line("a");
        field.set_values(["alice@example.com".to_string()], true);
        assert!(field.suggestions.is_open());
        field.paste("zz");
        assert!(!field.suggestions.is_open());

        field.set("al, bo");
        field.set_values(
            [
                "alice@example.com".to_string(),
                "bob@example.com".to_string(),
            ],
            true,
        );
        assert_eq!(field.suggestions.candidates()[0].value, "bob@example.com");
        press(&mut field, KeyCode::Home);
        assert_eq!(field.suggestions.candidates()[0].value, "alice@example.com");
    }

    #[test]
    fn a_form_moves_between_visible_fields_and_cycles_choices() {
        let mut form = Form {
            fields: vec![
                FormField::text("Address", Field::line("")),
                FormField {
                    hidden: true,
                    ..FormField::text("Password", Field::secret())
                },
                FormField::choice("Sign in with", vec!["password", "Microsoft"], 0),
            ],
            focus: 0,
        };
        form.key(&KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(form.focused_label(), "Sign in with");
        form.key(&KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(form.get("Sign in with"), "Microsoft");
        form.key(&KeyEvent::from(KeyCode::Char(' ')));
        assert_eq!(
            form.get("Sign in with"),
            "Microsoft",
            "Space reselects, never advances a radio group"
        );
        form.choose("Sign in with", "password");
        assert_eq!(form.get("Sign in with"), "password");
        form.key(&KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE));
        form.paste("me@example.com");
        assert_eq!(form.get("Address"), "me@example.com");
        form.set_values("Address", ["me@example.com.au".into()], true);
        assert!(form.focused_suggestions_open());
        form.key(&KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
        assert_eq!(form.focused_label(), "Sign in with");
        assert_eq!(form.get("Address"), "me@example.com");
    }

    #[test]
    fn uniform_radio_targets_follow_scrolled_rows_and_wide_labels() {
        use ratatui::layout::Rect;
        let mut form = Form {
            fields: vec![
                FormField::text("名称", Field::line("a b")),
                FormField::choice("传输", vec!["开启", "关闭"], 0),
            ],
            focus: 1,
        };
        let mut lines = vec![Line::from("form")];
        lines.extend(form.draw());
        let targets = form.account_rows(&mut lines, 1, Rect::new(9, 7, 35, 1), (4, 2));
        assert_eq!(lines.len(), 1);
        assert_eq!(targets.len(), 2);
        let (r, i, j) = targets[1];
        assert_eq!(r.y, 5);
        assert_eq!(
            r.x,
            5 + lines[0].spans[..2]
                .iter()
                .map(|s| s.width() as u16)
                .sum::<u16>()
        );
        form.radio(i, j);
        assert_eq!(form.get("传输"), "关闭");
    }

    #[test]
    fn a_many_path_field_takes_marked_files_and_refuses_folders() {
        let mut field = Field::paths("");
        field.suggestions.values(
            "",
            [
                robotou_core::suggest::Candidate {
                    value: "folder/".into(),
                    label: "folder/".into(),
                    folder: true,
                },
                robotou_core::suggest::Candidate {
                    value: "one.txt".into(),
                    label: "one.txt".into(),
                    folder: false,
                },
                robotou_core::suggest::Candidate {
                    value: "two.txt".into(),
                    label: "two.txt".into(),
                    folder: false,
                },
            ],
        );
        press(&mut field, KeyCode::Insert);
        assert_eq!(field.suggestions.marked_len(), 0);
        press(&mut field, KeyCode::Insert);
        press(&mut field, KeyCode::Enter);
        assert_eq!(
            field
                .suggestions
                .take_accepted_files()
                .into_iter()
                .map(|candidate| candidate.value)
                .collect::<Vec<_>>(),
            ["one.txt"]
        );
    }
}

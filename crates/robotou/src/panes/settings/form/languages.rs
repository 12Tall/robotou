//! Keep all server overrides searchable, but show just the chosen language.
//! The picker is view state and never becomes a config.toml value.
use super::*;

#[derive(Default)]
pub(super) struct Languages {
    chosen: Option<String>,
    fields: Vec<Row>,
    start: usize,
    shown: usize,
}

fn language(row: &Row) -> Option<&str> {
    let Row::Field(field) = row else { return None };
    match field.path.as_slice() {
        [Seg::Key(section), Seg::Key(name), Seg::Key(_)] if section == "lsp" => Some(name),
        _ => None,
    }
}

impl Form {
    pub(super) fn collect_languages(&mut self) {
        let Some(start) = self.rows.iter().position(|row| language(row).is_some()) else {
            self.languages = Languages::default();
            return;
        };
        let fields: Vec<_> = self.rows[start..]
            .iter()
            .take_while(|row| language(row).is_some())
            .cloned()
            .collect();
        let chosen = self
            .languages
            .chosen
            .take()
            .filter(|name| fields.iter().any(|row| language(row) == Some(name)));
        self.languages = Languages {
            chosen,
            start,
            shown: fields.len(),
            fields,
        };
        // The freshly built list contains every override. Its indices are
        // unrelated to the selection in the previous, compact form.
        let selected = std::mem::take(&mut self.selected);
        self.show_languages(false);
        self.selected = selected;
    }

    /// Re-map the selection when search temporarily indexes all overrides.
    pub(super) fn show_languages(&mut self, all: bool) {
        let list = &mut self.languages;
        if list.fields.is_empty() {
            return;
        }
        let start = list.start;
        let end = start + list.shown;
        let current = (start..end)
            .contains(&self.selected)
            .then(|| self.rows[self.selected].clone());
        if !all {
            if let Some(name) = current.as_ref().and_then(language) {
                list.chosen = Some(name.to_string());
            }
        }
        let visible = list
            .fields
            .iter()
            .filter(|row| all || language(row) == list.chosen.as_deref())
            .cloned()
            .collect::<Vec<_>>();
        list.shown = visible.len();
        if let Some(row) = current {
            self.selected = start + visible.iter().position(|r| r == &row).unwrap_or(0);
        } else if self.selected >= end {
            self.selected = self.selected - end + start + list.shown;
        }
        self.rows.splice(start..end, visible);
        if let Row::Field(picker) = &mut self.rows[start - 1] {
            picker.value = Some(
                list.chosen
                    .clone()
                    .unwrap_or_else(|| picker.default.clone()),
            );
        }
        self.targets.clear();
    }

    pub(super) fn choose_value(&mut self, field: Field, value: String) -> Outcome {
        if field.path.is_empty() {
            self.languages.chosen = (value != field.default).then_some(value);
            self.show_languages(false);
            self.suggestions.close();
            return Outcome::None;
        }
        Outcome::Change(Change::Set(field.path, Value::from(value)), field.label)
    }

    pub(super) fn finish_search(&mut self) {
        self.navigation.search = None;
        self.show_languages(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker(form: &Form) -> usize {
        form.rows
            .iter()
            .position(|row| matches!(row, Row::Field(f) if f.path.is_empty()))
            .unwrap()
    }

    #[test]
    fn compact_picker_and_reset_only_change_the_view() {
        let mut form = Form::new("");
        let index = picker(&form);
        let count = form.rows.len();
        assert!(matches!(
            form.rows[index - 3],
            Row::Heading("Language servers")
        ));
        assert!(matches!(form.rows[index + 1], Row::Heading("Add-ons")));
        form.selected = index;
        assert!(matches!(
            form.handle_key(&KeyCode::Right.into()),
            Outcome::None
        ));
        assert!(language(&form.rows[index + 1]).is_some());
        assert!(matches!(
            form.handle_key(&KeyCode::Delete.into()),
            Outcome::None
        ));
        assert_eq!(form.rows.len(), count);
        assert!(form.select("lsp.powershell.enabled"));
        assert_eq!(form.rows.len(), count + 3);
        let Outcome::Change(Change::Set(target, value), _) =
            form.handle_key(&KeyCode::Enter.into())
        else {
            panic!()
        };
        assert_eq!(target, path(&["lsp", "powershell", "enabled"]));
        assert_eq!(value.as_bool(), Some(false));
        assert!(!form.select("lsp.unknown.command"));
        assert_eq!(form.rows.len(), count + 3);
    }

    #[test]
    fn hidden_commands_are_searchable_and_escape_restores_the_previous_language() {
        let text = "[lsp.powershell]\ncommand = ['my-lsp']\n";
        let mut form = Form::new(text);
        let count = form.rows.len();
        assert!(form.select("lsp.powershell.command"));
        let selected = form.selected;
        form.start_search();
        form.update_search("lsp.ruby.command");
        form.reload_preserving_edit(text);
        form.handle_key(&KeyCode::Esc.into());
        assert_eq!(form.selected, selected);
        assert_eq!(
            form.selected_field().unwrap().value.as_deref(),
            Some("my-lsp")
        );
        form.start_search();
        form.update_search("lsp.ruby.command");
        form.handle_key(&KeyCode::Enter.into());
        assert_eq!(form.rows.len(), count + 2);
        assert_eq!(
            form.selected_field().unwrap().path,
            path(&["lsp", "ruby", "command"])
        );
        form.handle_key(&KeyCode::Enter.into());
        form.reload_preserving_edit(text);
        assert!(form.editing.is_some());
        assert_eq!(language(&form.rows[form.selected]), Some("ruby"));
    }

    #[test]
    fn narrow_picker_click_and_keyboard_accept_or_cancel() {
        let mut form = Form::new("");
        form.selected = picker(&form);
        let area = Rect::new(0, 0, 42, 8);
        form.render(area, (0, 0), &mut Buffer::empty(area), true);
        let row = form
            .targets
            .iter()
            .find(|(_, i)| *i == form.selected)
            .unwrap()
            .0;
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: form.value_x,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert!(matches!(form.handle_mouse(&click), Outcome::None));
        assert!(form.choosing());
        form.handle_key(&KeyCode::Esc.into());
        assert!(!form.choosing());
        assert!(form.languages.chosen.is_none());
        form.handle_key(&KeyCode::Enter.into());
        form.handle_key(&KeyCode::Down.into());
        assert!(matches!(
            form.handle_key(&KeyCode::Tab.into()),
            Outcome::None
        ));
        assert!(form.languages.chosen.is_some());
        assert!(!form.choosing());
    }
}

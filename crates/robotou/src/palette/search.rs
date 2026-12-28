//! Search the same setting names and shortcuts that the UI exposes.
use super::{fuzzy_contains, Action, App, Group, KeyCode, KeyEvent, Row};
use crate::panes::settings::form;
use robotou_core::i18n::{catalog, tr, Lang};
use robotou_core::keymap::Chord;
use std::sync::OnceLock;

/// Sections and entry points outside the fixed settings grid.
pub(crate) const EXTRA_SETTINGS: &[(&str, &str, &str)] = &[
    (
        "lsp",
        "Language servers",
        "Language servers: their commands, or enabled = false",
    ),
    (
        "lsp.install",
        "Language servers",
        "Ask once per project, always install on file open, or never install",
    ),
    (
        "lsp.install_root",
        "Language servers",
        "LSP installation root",
    ),
    (
        "remote.hosts",
        "Remote hosts",
        "Remote hosts: id, destination, root",
    ),
];

struct Setting {
    path: String,
    help: &'static str,
    terms: String,
}

impl Setting {
    fn new(path: String, heading: &str, label: &str, help: &'static str) -> Self {
        let mut terms = path.clone();
        let zh = catalog(Lang::ZhCn);
        // Keep the section on either side so both "同步日历" and "日历同步" match.
        for word in [heading, label, help, heading] {
            terms.push(' ');
            terms.push_str(word);
            if let Some(translation) = zh.get(word) {
                terms.push(' ');
                terms.push_str(translation);
            }
        }
        Self {
            path,
            help,
            terms: terms.to_lowercase(),
        }
    }
}

// Only static metadata is cached. Enabled states, account data and user values
// are neither search terms nor part of the displayed result.
fn settings() -> &'static [Setting] {
    static INDEX: OnceLock<Vec<Setting>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut fields: Vec<_> = form::fixed_fields()
            .map(|(heading, section, key)| {
                Setting::new(
                    format!("{section}.{key}"),
                    heading,
                    key,
                    form::help_of(section, key),
                )
            })
            .collect();
        for &(path, heading, help) in EXTRA_SETTINGS {
            fields.push(Setting::new(path.to_owned(), heading, "", help));
        }
        fields.push(Setting::new(
            "ui.launcher_order".into(),
            "Add-ons",
            "Launcher order",
            "Space-separated IDs, e.g. db mail otp calendar todo. Settings stays last.",
        ));
        fields.push(Setting::new(
            "addons.quark.auto_mount".to_owned(),
            "Add-ons",
            "Mount Quark Drive at .drive",
            "After sign-in, mount Robotou/<workspace name> read-write. Same-name workspaces share files, including over SSH.",
        ));
        for addon in crate::addons::descriptors() {
            fields.push(Setting::new(
                format!("addons.{}.enabled", addon.id),
                "Add-ons",
                addon.title,
                "Bundled add-on enabled for this profile",
            ));
        }
        fields
    })
}

pub(super) fn append_settings(rows: &mut Vec<Row>, query: &str) {
    let mut found = Vec::new();
    for field in settings() {
        let literal = query
            .split_whitespace()
            .all(|word| field.terms.contains(word));
        if literal || fuzzy_contains(&field.terms, query) {
            found.push((!literal, field));
        }
    }
    found.sort_by_key(|(fuzzy, field)| (field.path != query, *fuzzy));
    rows.extend(found.into_iter().map(|(_, field)| Row {
        group: Group::Settings,
        label: if field.path == "lsp" {
            "[lsp]".into()
        } else {
            field.path.clone()
        },
        detail: tr(field.help).to_owned(),
        key: String::new(),
        path_folder: false,
        action: Action::Setting(field.path.clone()),
    }));
}

fn exact_file(rows: &[Row], query: &str) -> bool {
    rows.iter()
        .any(|row| matches!(row.action, Action::File(_)) && row.label.eq_ignore_ascii_case(query))
}

pub(super) fn prefer_exact(rows: &mut [Row], query: &str) {
    if exact_file(rows, query) {
        return;
    }
    // Never promote a remembered command line with old arguments.
    if let Some(index) = rows.iter().position(|row| match &row.action {
        Action::Setting(path) => path == query,
        Action::Command { id, .. } => {
            id.eq_ignore_ascii_case(query) || row.label.eq_ignore_ascii_case(query)
        }
        _ => false,
    }) {
        rows[..=index].rotate_right(1);
    }
}

impl App {
    pub(super) fn prefer_shortcut(&self, rows: &mut Vec<Row>, query: &str) {
        // Display names capitalize letters. Only an explicit Shift means Shift here.
        let Ok(chord) = Chord::parse(&query.to_ascii_lowercase()) else {
            return;
        };
        if !query.contains('+') && !matches!(chord.code, KeyCode::F(_)) {
            return;
        }
        let key = KeyEvent::new(chord.code, chord.mods);
        let Some(binding) = self
            .keymap
            .lookup(&key, Some(self.focused_kind().context()))
        else {
            return;
        };
        let id = binding.command.as_str();
        if id == "pane.key" {
            return;
        }
        let id = if id == "editor.close_tab" && self.focused_sub_tab_count() <= 1 {
            "pane.close"
        } else {
            id
        };
        if !crate::addons::command_visible(id) {
            return;
        }
        let Some(spec) = self.registry.get(id) else {
            return;
        };
        let mut row = self.command_row(spec, Group::Commands);
        row.key = chord.to_string();
        row.action = Action::Shortcut(key);
        rows.retain(|r| !matches!(&r.action, Action::Command { id: other, .. } if other == id));
        if exact_file(rows, query) {
            rows.push(row);
        } else {
            rows.insert(0, row);
        }
    }
}

#[cfg(test)]
mod tests;

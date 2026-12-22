use super::*;
use recovery::PAGE_SIZE;
use std::collections::BTreeSet;

pub(super) struct History {
    page: recovery::Page,
    query: String,
    matches: Vec<usize>,
    offset: usize,
    selected: usize,
    // Positions in the full filtered list. Loading older records only appends to it.
    marked: BTreeSet<usize>,
    batch: Vec<recovery::Backup>,
    choice: Option<usize>,
    original: Option<Box<recovery::Original>>,
}

impl History {
    pub(super) fn new(page: recovery::Page) -> Self {
        Self {
            matches: (0..page.items.len()).collect(),
            page,
            query: String::new(),
            offset: 0,
            selected: 0,
            marked: BTreeSet::new(),
            batch: Vec::new(),
            choice: None,
            original: None,
        }
    }

    pub(super) fn query(&self) -> &str {
        &self.query
    }

    fn filter(&mut self) {
        self.marked.clear();
        let lower = self.query.to_lowercase();
        self.matches = self
            .page
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.matches(&lower).then_some(i))
            .collect();
        self.offset = 0;
        self.selected = 0;
    }

    pub(super) fn paste(&mut self, text: &str) {
        if self.choice.is_none() {
            let before = self.query.len();
            append_query(&mut self.query, text);
            if self.query.len() != before {
                self.filter();
            }
        }
    }

    pub(super) fn clear_filter(&mut self) -> bool {
        if self.query.is_empty() {
            return false;
        }
        self.query.clear();
        self.filter();
        true
    }

    pub(super) fn refresh(&mut self, page: recovery::Page) {
        self.dismiss_preview();
        self.page = page;
        self.filter();
    }

    pub(super) fn append(&mut self, page: recovery::Page) {
        let first = self.matches.len();
        let lower = self.query.to_lowercase();
        for item in page.items {
            if item.matches(&lower) {
                self.matches.push(self.page.items.len());
            }
            self.page.items.push(item);
        }
        self.page.more = page.more;
        if self.matches.len() > first {
            self.focus(first);
        } else {
            self.choose(self.selected);
        }
    }

    fn visible(&self) -> &[usize] {
        &self.matches[self.offset..self.matches.len().min(self.offset + PAGE_SIZE)]
    }

    fn can_load(&self) -> bool {
        self.offset + PAGE_SIZE >= self.matches.len() && self.page.more.is_some()
    }

    fn selected_backup(&self) -> &recovery::Backup {
        &self.page.items[self.visible()[self.selected]]
    }

    fn focus(&mut self, position: usize) {
        self.offset = position / PAGE_SIZE * PAGE_SIZE;
        self.selected = position % PAGE_SIZE;
    }

    pub(super) fn completed(&mut self, restored: &[Entry], here: bool) -> bool {
        let position = self.offset + self.selected;
        // Removing completed items shifts both the page and filtered indices.
        let marked_ids: BTreeSet<_> = self
            .marked
            .iter()
            .map(|&pos| self.page.items[self.matches[pos]].item.id.clone())
            .collect();
        self.page.completed(restored, here);
        self.filter();
        if !marked_ids.is_empty() {
            for (pos, &index) in self.matches.iter().enumerate() {
                if marked_ids.contains(&self.page.items[index].item.id) {
                    self.marked.insert(pos);
                }
            }
        }
        self.focus(
            self.marked
                .first()
                .copied()
                .unwrap_or(position.min(self.matches.len().saturating_sub(1))),
        );
        self.page.items.is_empty() && self.page.more.is_none()
    }

    pub(super) fn clear_marks(&mut self) -> bool {
        let had_marks = !self.marked.is_empty();
        self.marked.clear();
        had_marks
    }

    fn toggle_marks(&mut self, range: std::ops::Range<usize>, app: &mut App) -> bool {
        let marked_here = self.marked.range(range.clone()).count();
        if marked_here == range.len() {
            self.marked.retain(|pos| !range.contains(pos));
        } else if self.marked.len() - marked_here + range.len() > PAGE_SIZE {
            app.notify(tr("Select up to 8 backups across all pages."));
            return false;
        } else {
            self.marked.extend(range);
        }
        true
    }

    fn next(&mut self) -> Option<Task> {
        if self.offset + PAGE_SIZE < self.matches.len() {
            self.offset += PAGE_SIZE;
            self.selected = 0;
            None
        } else {
            self.page
                .more
                .clone()
                .map(|cursor| Task::More(cursor, self.query.clone()))
        }
    }

    pub(super) fn preview(&mut self, original: Option<Box<recovery::Original>>) {
        self.original = original;
        self.choice = Some(0);
    }

    pub(super) fn dismiss_preview(&mut self) -> bool {
        self.original = None;
        self.batch.clear();
        self.choice.take().is_some()
    }

    pub(super) fn cursor(&self) -> usize {
        self.choice.unwrap_or(self.selected)
    }

    pub(super) fn choose(&mut self, at: usize) {
        if let Some(choice) = &mut self.choice {
            *choice = at.min(1 + usize::from(self.original.is_some()) + self.batch.len());
        } else {
            let rows = self.visible().len() + usize::from(self.can_load());
            self.selected = at.min(rows.saturating_sub(1));
        }
    }

    pub(super) fn header(&self, folder: &str) -> String {
        if !self.batch.is_empty() {
            let choice = self.choice.unwrap_or(0);
            if choice >= 2 {
                return format!("/{folder}/{}", self.batch[choice - 2].target_name);
            }
            return format!("{}  /{folder}", tr("Restore to current folder"));
        }
        if let (Some(0), Some(original)) = (self.choice, &self.original) {
            let path = folder_path(&original.folder);
            return format!("/{path}/{}", original.backup.target_name);
        }
        if self.choice.is_some() {
            let backup = self.selected_backup();
            return format!("/{folder}/{}", backup.target_name);
        }
        let more = if self.page.more.is_some() { "+" } else { "" };
        let count = if self.marked.is_empty() {
            String::new()
        } else {
            format!("  {} {}/{PAGE_SIZE}", tr("Marked:"), self.marked.len())
        };
        format!(
            "{} {}/{}{more}  · /{folder}  {}{count}",
            tr("Quark recovery"),
            self.offset / PAGE_SIZE + 1,
            self.matches.len().div_ceil(PAGE_SIZE).max(1),
            self.query
        )
    }

    pub(super) fn rows(&self, folder: &Folder) -> Vec<String> {
        if !self.batch.is_empty() {
            let mut rows = vec![
                format!("{} ({})", tr("Restore selected here"), self.batch.len()),
                tr("Cancel").into(),
            ];
            rows.extend(
                self.batch
                    .iter()
                    .map(|b| format!("{}  {}", b.time, b.target_name)),
            );
            return rows;
        }
        if self.choice.is_some() {
            let backup = self.selected_backup();
            let mut rows = Vec::new();
            if let Some(original) = &self.original {
                rows.push(format!(
                    "{}  /{}/{}",
                    tr("Restore to original folder"),
                    folder_path(&original.folder),
                    original.backup.target_name
                ));
                rows.push(format!(
                    "{}  /{}/{}",
                    tr("Restore to current folder"),
                    folder_path(folder),
                    backup.target_name
                ));
            } else {
                let here = if backup.lookup_original {
                    tr("Original folder unavailable. Move backup here")
                } else {
                    tr("Move backup here")
                };
                rows.push(format!("{here}  {}", backup.time));
            }
            rows.push(tr("Cancel").into());
            return rows;
        }
        let mut rows: Vec<_> = self
            .visible()
            .iter()
            .enumerate()
            .map(|(row, &index)| {
                let b = &self.page.items[index];
                let suffix = if b.item.dir {
                    "/".to_string()
                } else {
                    format!("   {} B", b.item.size)
                };
                let mark = if self.marked.contains(&(self.offset + row)) {
                    "[x] "
                } else {
                    "[ ] "
                };
                format!("{mark}{}  {}{}", b.time, b.item.name, suffix)
            })
            .collect();
        if self.can_load() {
            let label = if self.query.is_empty() {
                tr("Load older backups")
            } else {
                tr("Search older backups")
            };
            rows.push(label.into());
        }
        if rows.is_empty() {
            rows.push(
                if self.query.is_empty() {
                    tr("No restorable backups")
                } else {
                    tr("No matching backups")
                }
                .into(),
            );
        }
        rows
    }

    pub(super) fn keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.choice.is_some() {
            return vec![("Enter", "confirm"), ("Esc", "cancel")];
        }
        let mut keys = vec![
            if self.selected == self.visible().len() && self.can_load() {
                ("Enter", "load more")
            } else if !self.marked.is_empty() {
                ("Enter", "preview marked")
            } else {
                ("Enter", "preview restore")
            },
            ("Space", "mark"),
            ("Ctrl+A", "select page"),
            ("type", "filter"),
            ("F5", "refresh"),
            (
                "Esc",
                if self.marked.is_empty() {
                    "back"
                } else {
                    "clear marks"
                },
            ),
        ];
        if self.matches.len() > PAGE_SIZE || self.page.more.is_some() {
            keys.insert(1, ("PgUp/PgDn", "change page"));
        }
        keys
    }
}

impl Picker {
    pub(crate) fn previewing_restore(&self) -> bool {
        self.history.as_ref().is_some_and(|h| h.choice.is_some())
    }

    pub(crate) fn on_backup_row(&self) -> bool {
        self.worker.is_none()
            && self.error.is_none()
            && self
                .history
                .as_ref()
                .is_some_and(|h| h.choice.is_none() && h.selected < h.visible().len())
    }

    pub(crate) fn scroll(&mut self, up: bool) {
        if self.on_backup_row() {
            let h = self.history.as_mut().unwrap();
            let pos = h.offset + h.selected;
            if up || pos + 1 < h.matches.len() {
                h.focus(if up { pos.saturating_sub(1) } else { pos + 1 });
                return;
            }
        }
        self.choose(if up {
            self.cursor().saturating_sub(1)
        } else {
            self.cursor() + 1
        });
    }

    pub(super) fn load_history(&mut self, app: &App) {
        if app.quark_mount.is_some() {
            self.error = Some(Error::Mounted);
        } else {
            let query = self.history.as_ref().map_or("", History::query).to_owned();
            self.start(Task::History(self.folder.clone(), query));
        }
    }

    pub(super) fn history_key(&mut self, key: KeyEvent, app: &mut App) {
        let history = self.history.as_mut().unwrap();
        let once = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Up => history.choose(history.cursor().saturating_sub(1)),
            KeyCode::Down => history.choose(history.cursor() + 1),
            KeyCode::Home => history.choose(0),
            KeyCode::End => history.choose(usize::MAX),
            KeyCode::Enter if once && !history.batch.is_empty() => match history.choice {
                Some(0) if app.quark_mount.is_none() => {
                    let backups = std::mem::take(&mut history.batch);
                    history.dismiss_preview();
                    self.start(Task::Restore(self.folder.clone(), backups));
                }
                Some(0) => self.error = Some(Error::Mounted),
                Some(1) => {
                    history.dismiss_preview();
                }
                _ => (),
            },
            KeyCode::Enter
                if once
                    && history.choice.is_none()
                    && history.selected == history.visible().len() =>
            {
                if let Some(task) = history.next() {
                    self.start(task);
                }
            }
            KeyCode::Enter if once && history.marked.len() > 1 => {
                history.batch = history
                    .page
                    .plan(history.marked.iter().map(|&pos| history.matches[pos]));
                history.preview(None);
            }
            KeyCode::Enter if once => {
                if let Some(&pos) = history.marked.first() {
                    history.focus(pos);
                }
                let backup = &history.page.items[history.visible()[history.selected]];
                let Some(choice) = history.choice else {
                    if backup.lookup_original {
                        let task = Task::Preview(self.folder.clone(), Box::new(backup.clone()));
                        self.start(task);
                    } else {
                        history.preview(None);
                    }
                    return;
                };
                if choice > usize::from(history.original.is_some()) {
                    history.dismiss_preview();
                    return;
                }
                if app.quark_mount.is_some() {
                    self.error = Some(Error::Mounted);
                    return;
                }
                let (folder, backup) = match (choice, history.original.take()) {
                    (0, Some(original)) => (original.folder, original.backup),
                    _ => (self.folder.clone(), backup.clone()),
                };
                history.dismiss_preview();
                self.start(Task::Restore(folder, vec![backup]));
            }
            _ if history.choice.is_some() => (),
            KeyCode::Char(' ') if key.modifiers.is_empty() => {
                let len = history.visible().len();
                let pos = history.offset + history.selected;
                if once && history.selected < len && history.toggle_marks(pos..pos + 1, app) {
                    history.selected = (history.selected + 1).min(len - 1);
                }
            }
            _ if robotou_core::keymap::control(&key, 'a') && once => {
                let page = history.offset..history.offset + history.visible().len();
                history.toggle_marks(page, app);
            }
            KeyCode::PageUp if once => {
                history.offset = history.offset.saturating_sub(PAGE_SIZE);
                history.selected = 0;
            }
            KeyCode::PageDown if once => {
                if let Some(task) = history.next() {
                    self.start(task);
                }
            }
            KeyCode::F(5) if once => self.load_history(app),
            KeyCode::Backspace if !history.query.is_empty() => {
                history.query.pop();
                history.filter();
            }
            _ if robotou_core::keymap::control(&key, 'u') => {
                history.clear_filter();
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
            {
                history.paste(&ch.to_string())
            }
            _ => (),
        }
    }
}

//! Folder management in the picker: F7 create, and an in-app cut/paste Move.
//! The cut item lives only in the picker, never in the OS clipboard. A move is
//! a single checked cloud call. It is never retried. A lost reply is resolved
//! by reading both folders again.
use super::*;

/// The item chosen with Ctrl+X and the folder it was listed in.
#[derive(Clone)]
pub(super) struct Clip {
    pub from: Folder,
    pub entry: Entry,
}

fn parent_id(path: &Folder) -> &str {
    path.last().map_or("0", |p| p.0.as_str())
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Checks shared by the key handler (on cached data) and the worker (after
/// re-reading the cloud): recovery paths, same folder, self and descendants.
pub(super) fn check(from: &Folder, entry: &Entry, to: &Folder) -> Result<()> {
    if !recovery::deletable(from, entry) || !recovery::deletable(to, entry) {
        return Err(Error::RecoveryFolder);
    }
    // Paths are lists of cloud ids from the root, so containment covers the
    // item itself and every descendant regardless of names.
    if parent_id(from) == parent_id(to) || to.iter().any(|(id, _)| *id == entry.id) {
        return Err(Error::MoveTarget);
    }
    if to.len() >= drive::MAX_DEPTH {
        return Err(Error::Limit);
    }
    Ok(())
}

pub(super) fn mount_blocks(app: &App, path: &Folder, item: &Entry, delete: bool) -> Option<Error> {
    if delete && app.quark_mount.is_some() {
        return Some(Error::DeleteMounted);
    }
    app.quark_workspace
        .protects(path, item)
        .then_some(Error::WorkspaceMounted)
}

impl Picker {
    pub(super) fn new_folder(&mut self) {
        self.naming = Some(editor::Naming {
            old: None,
            value: String::new(),
            folder: true,
        });
    }

    /// Ctrl+X: remember the selected item. Ctrl+X again on it clears.
    pub(super) fn cut(&mut self, app: &mut App) {
        let Some(&index) = self.matches.get(self.selected) else {
            return;
        };
        let entry = self.entries[index].clone();
        if self.clip.as_ref().is_some_and(|c| c.entry.id == entry.id) {
            self.clip = None;
            return;
        }
        if let Some(error) = mount_blocks(app, &self.folder, &entry, false) {
            self.error = Some(error);
            return;
        }
        if !recovery::deletable(&self.folder, &entry) {
            self.error = Some(Error::RecoveryFolder);
            return;
        }
        let name = entry.name.clone();
        self.clip = Some(Clip {
            from: self.folder.clone(),
            entry,
        });
        app.notify(format!(
            "{}  {name}  · {}",
            tr("Cut for move"),
            tr("Open the destination folder and press Ctrl+V")
        ));
    }

    /// Ctrl+V: validate against the current listing and show the preview.
    pub(super) fn paste_move(&mut self) {
        let Some(clip) = &self.clip else {
            return;
        };
        let to = self.folder.clone();
        if let Err(error) = check(&clip.from, &clip.entry, &to) {
            self.error = Some(error);
        } else if self
            .entries
            .iter()
            .any(|e| same_name(&e.name, &clip.entry.name))
        {
            self.error = Some(Error::Exists);
        } else {
            self.move_to = Some((to, self.selected));
            self.selected = 0;
        }
    }

    pub(super) fn move_rows(&self) -> Option<Vec<String>> {
        let ((to, _), clip) = (self.move_to.as_ref()?, self.clip.as_ref()?);
        let name = &clip.entry.name;
        let slash = if clip.entry.dir { "/" } else { "" };
        let path = |f: &Folder| {
            let p = folder_path(f);
            if p.is_empty() {
                String::new()
            } else {
                format!("{p}/")
            }
        };
        Some(vec![
            format!("{}  /{}{name}{slash}", tr("Move here"), path(to)),
            tr("Cancel").into(),
            format!("{}  /{}{name}{slash}", tr("From"), path(&clip.from)),
        ])
    }

    /// Keys while the preview is shown. Enter on row 0 submits, Esc cancels.
    pub(super) fn move_key(&mut self, key: KeyEvent, app: &App) {
        let once = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Up | KeyCode::Home => self.selected = 0,
            KeyCode::Down | KeyCode::End | KeyCode::Tab => self.selected = 1,
            KeyCode::Enter | KeyCode::Esc if once => {
                let (to, previous) = self.move_to.take().unwrap();
                let confirm = key.code == KeyCode::Enter && self.selected == 0;
                self.selected = previous;
                // The listing cannot change while the preview is open, but
                // re-check in case a reply arrived in between.
                if confirm && to == self.folder {
                    if let Some(clip) = self.clip.clone() {
                        if let Some(error) = mount_blocks(app, &clip.from, &clip.entry, false) {
                            self.error = Some(error);
                        } else {
                            self.start(Task::Move(clip, to));
                        }
                    }
                }
            }
            _ => (),
        }
    }
}

impl Picker {
    pub(super) fn browsing(&self) -> bool {
        self.actions.is_none()
            && self.worker.is_none()
            && self.local.is_none()
            && self.workspace.is_none()
            && self.document.is_none()
            && self.naming.is_none()
            && !self.qr_active()
            && self.attached.is_none()
            && self.error.is_none()
            && self.confirm.is_none()
            && self.deleting.is_none()
            && self.history.is_none()
            && self.move_to.is_none()
    }

    pub(crate) fn open_actions(&mut self, index: usize) {
        if !self.browsing() {
            return;
        }
        if !self.matches.is_empty() && index >= self.matches.len() {
            return;
        }
        self.actions = Some(index);
        self.selected = 0;
    }

    pub(super) fn actions(&self) -> Vec<(&'static str, KeyEvent)> {
        let mut rows = vec![
            ("Upload from this machine", KeyCode::Char('u').into()),
            ("New folder…", KeyCode::F(7).into()),
        ];
        if let Some(index) = self.actions.and_then(|i| self.matches.get(i)) {
            rows.push(("Download to this machine", KeyCode::Char('d').into()));
            rows.push((
                "Copy to workspace",
                KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            ));
            if self.entries[*index].dir {
                rows.push(("mount folder", KeyCode::F(6).into()));
            }
            rows.push(("Rename", KeyCode::F(2).into()));
            rows.push((
                "Cut for move",
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            ));
        }
        if self.clip.is_some() {
            rows.push((
                "Move here",
                KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            ));
        }
        if self.actions.is_some_and(|i| i < self.matches.len()) {
            rows.push(("Move to Robotou-Recovery", KeyCode::Delete.into()));
        }
        if !self.folder.is_empty() {
            rows.push(("parent", KeyCode::Backspace.into()));
        }
        rows.push(("Workspace mount", KeyCode::F(8).into()));
        rows.push(("Cancel", KeyCode::Esc.into()));
        rows
    }

    pub(super) fn action_rows(&self) -> Vec<String> {
        self.actions()
            .iter()
            .map(|(label, _)| tr(label).to_owned())
            .collect()
    }

    pub(super) fn action_key(&mut self, key: KeyEvent) -> Option<KeyEvent> {
        match key.code {
            KeyCode::Up | KeyCode::BackTab => self.choose(self.selected.saturating_sub(1)),
            KeyCode::Down | KeyCode::Tab => self.choose(self.selected + 1),
            KeyCode::Home => self.choose(0),
            KeyCode::End => self.choose(usize::MAX),
            KeyCode::Enter | KeyCode::Esc if key.kind == KeyEventKind::Press => {
                let action = self.actions().get(self.selected).map(|(_, key)| *key)?;
                self.selected = self.actions.take()?;
                if key.code == KeyCode::Enter && action.code != KeyCode::Esc {
                    if action.code == KeyCode::Backspace {
                        self.query.clear();
                    }
                    return Some(action);
                }
            }
            _ => {}
        }
        None
    }
}

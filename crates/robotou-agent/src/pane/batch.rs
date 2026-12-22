//! One checklist for independent writes in one workspace. Decisions stay in the chat until
//! confirmation, then use the same dispatch and version checks as single cards.
use super::*;
use crate::chat::FileBatch;
use robotou_core::pane::{AgentFileChange, AgentFileReview};

const MAX_FILES: usize = 24;
const MAX_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn record(chat: &mut Chat, change: AgentFileChange) {
    chat.changes.retain(|item| item.file != change.file);
    chat.changes.insert(0, change);
    let mut bytes = 0;
    let keep = chat
        .changes
        .iter()
        .take(MAX_FILES)
        .take_while(|item| {
            if let Some((old, new)) = item.replacement() {
                bytes += old.len() + new.len();
            }
            bytes <= MAX_BYTES
        })
        .count();
    chat.changes.truncate(keep);
}

fn history_preview(item: &AgentFileChange) -> Vec<String> {
    match item.replacement() {
        Some((old, new)) => crate::diff::file_preview(old, new),
        None => item.versions.as_ref().err().cloned().into_iter().collect(),
    }
}

pub(super) fn restored(chat: &mut Chat, file: &Path, result: Result<(), String>) {
    let Some(change) = chat.changes.iter_mut().find(|item| item.file == file) else {
        return;
    };
    let error = result.is_err();
    let status = match result {
        Ok(()) => {
            change.undone = !change.undone;
            if change.undone {
                t!("Undone")
            } else {
                t!("Reapplied")
            }
        }
        Err(reason) => reason,
    };
    let path = draw::safe_chars(&change.path).collect::<String>();
    chat.view.push(ViewItem::Notice {
        text: format!("{status} · {path}"),
        error,
    });
    chat.scroll = 0;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Focus(usize),
    Toggle,
    Diff,
    Undo,
    Review,
    Back,
    Confirm,
}

pub(super) fn start_if_ready(chat: &mut Chat) {
    let calls = &chat.run.calls;
    if calls.len() < 2 || chat.run.reason_for.is_some() {
        return;
    }
    let mut paths = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut origin = None;
    for call in calls {
        let (file, workspace) = match &call.review {
            Some(AgentFileReview::Local { file, .. }) => (file, None),
            Some(AgentFileReview::Remote {
                file,
                workspace_generation,
                ..
            }) => (file, Some(*workspace_generation)),
            _ => return,
        };
        if origin
            .replace(workspace)
            .is_some_and(|previous| previous != workspace)
        {
            return;
        }
        if !matches!(call.name.as_str(), "edit_file" | "write_file")
            || call.sent
            || call.decision.is_some()
            || call.result.is_some()
            || !paths.insert(file)
            || !ids.insert(&call.id)
        {
            return;
        }
    }
    chat.run.batch = Some(FileBatch::default());
    chat.scroll = 0;
}

impl AgentPane {
    pub(super) fn open_changes(&mut self) -> Result<(), String> {
        if self.host.is_some() {
            return Err(t!("File history is available in local workspaces only."));
        }
        let chat = self.active_chat_mut();
        if chat.is_busy() || chat.run.batch.is_some() {
            return Err(t!("Finish the current review or reply first."));
        }
        let Some(first) = chat.changes.first() else {
            return Err(t!(
                "No local changes yet. Approve a file edit in this chat first."
            ));
        };
        chat.run.batch = Some(FileBatch {
            history_preview: Some(history_preview(first)),
            ..Default::default()
        });
        chat.scroll = 0;
        self.selection = None;
        self.hits.clear();
        Ok(())
    }

    pub(super) fn batch_action(&mut self, action: Action, ctx: &mut Ctx) {
        if action == Action::Diff {
            self.open_proposal(ctx);
            return;
        }
        let chat = self.active_chat_mut();
        let Some(batch) = &mut chat.run.batch else {
            return;
        };
        let history = batch.history_preview.is_some();
        let count = if history {
            chat.changes.len()
        } else {
            chat.run.calls.len()
        };
        let previous = batch.cursor;
        match action {
            Action::Back if batch.confirming => batch.confirming = false,
            Action::Back => chat.run.batch = None, // original, individual cards
            Action::Confirm if batch.confirming => {
                let marked = chat.run.batch.take().unwrap().marked;
                if history {
                    chat.confirmed_changes = marked
                        .into_iter()
                        .map(|i| chat.changes[i].clone())
                        .collect();
                    ctx.restore_agent_files(chat.id);
                    self.hits.clear();
                    self.selection = None;
                    return;
                }
                for i in 0..count {
                    let id = chat.run.calls[i].id.clone();
                    if marked.contains(&i) {
                        chat.approve(&id, false);
                    } else {
                        chat.reject(&id, None);
                    }
                }
                self.hits.clear();
                self.dispatch(self.active, ctx);
                return;
            }
            _ if batch.confirming => return,
            Action::Focus(i) if i < count => batch.cursor = i,
            Action::Toggle => {
                let i = batch.cursor;
                if history && chat.changes[i].versions.is_err() {
                    return;
                }
                if !batch.marked.remove(&i) {
                    batch.marked.insert(i);
                }
                if batch.undo.len() == 100 {
                    batch.undo.remove(0);
                }
                batch.undo.push(i);
            }
            Action::Undo => {
                if let Some(i) = batch.undo.pop() {
                    batch.cursor = i;
                    if !batch.marked.remove(&i) {
                        batch.marked.insert(i);
                    }
                }
            }
            Action::Review if history && batch.marked.is_empty() => {
                ctx.notify(t!("Mark at least one file to review."));
                return;
            }
            Action::Review => batch.confirming = true,
            _ => return,
        }
        if let Some(batch) = &mut chat.run.batch {
            if history && previous != batch.cursor {
                batch.history_preview = Some(history_preview(&chat.changes[batch.cursor]));
            }
        }
        chat.scroll = 0;
        self.hits.clear();
        self.selection = None;
    }

    pub(super) fn batch_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> bool {
        let chat = self.active_chat();
        let Some(batch) = &chat.run.batch else {
            return false;
        };
        let n = if batch.history_preview.is_some() {
            chat.changes.len()
        } else {
            chat.run.calls.len()
        };
        let action = match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE) => Action::Focus((batch.cursor + n - 1) % n),
            (KeyCode::Down, KeyModifiers::NONE) => Action::Focus((batch.cursor + 1) % n),
            (KeyCode::Char(' '), KeyModifiers::NONE) => Action::Toggle,
            (KeyCode::Char('z'), KeyModifiers::CONTROL) => Action::Undo,
            (KeyCode::Enter, KeyModifiers::NONE) => Action::Review,
            (KeyCode::Esc, KeyModifiers::NONE) => Action::Back,
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => Action::Confirm,
            (KeyCode::PageUp | KeyCode::PageDown, _) => return false,
            _ => return true,
        };
        if key.kind == KeyEventKind::Press || matches!(action, Action::Focus(_)) {
            self.batch_action(action, ctx);
        }
        true
    }
}

const ITEMS: &[(&str, &str, &str, Action)] = &[
    ("Space", "Toggle file", "agent.batch_toggle", Action::Toggle),
    ("Ctrl+Z", "Undo selection", "agent.batch_undo", Action::Undo),
    (
        "Enter",
        "Review choices",
        "agent.batch_review",
        Action::Review,
    ),
    ("Esc", "Individual cards", "agent.batch_back", Action::Back),
];

pub(super) fn command(id: &str) -> Option<Action> {
    ITEMS.iter().find(|item| item.2 == id).map(|item| item.3)
}

pub(super) fn selectable(chat: &Chat, batch: &FileBatch) -> bool {
    batch.history_preview.is_none() || chat.changes[batch.cursor].versions.is_ok()
}

pub(super) fn menu(chat: &Chat, batch: &FileBatch) -> Vec<MenuItem> {
    if batch.confirming {
        return vec![MenuItem {
            key: "Esc".into(),
            label: "Back".into(),
            command: "agent.batch_back".into(),
        }];
    }
    ITEMS
        .iter()
        .filter(|item| match item.3 {
            Action::Toggle => selectable(chat, batch),
            Action::Review => batch.history_preview.is_none() || !batch.marked.is_empty(),
            _ => true,
        })
        .map(|&(key, label, command, _)| MenuItem {
            key: key.into(),
            label: if batch.history_preview.is_some() && key == "Esc" {
                "Back"
            } else {
                label
            }
            .into(),
            command: command.into(),
        })
        .collect()
}

pub(super) fn hints(chat: &Chat, batch: &FileBatch) -> Vec<(String, String)> {
    if batch.confirming {
        return vec![
            ("Ctrl+S".into(), "Confirm decisions".into()),
            ("Esc".into(), "Back".into()),
        ];
    }
    let mut hints = vec![("↑↓".into(), "choose".into())];
    if selectable(chat, batch) {
        hints.push(("d".into(), "Full diff".into()));
    }
    hints.extend(
        menu(chat, batch)
            .into_iter()
            .map(|item| (item.key, item.label)),
    );
    hints
}

//! Cross-pane task actions never pass a task ID to the events connection.
use super::{open, Board, Draft, Form, Key, KeyCode, Mode, Planner, Schedule};
use crate::todo::Tasks;
use anyhow::{ensure, Context, Result};
use robotou_core::i18n::tr;
use rusqlite::Connection;
use std::path::Path;

fn enabled() -> Result<()> {
    ensure!(
        crate::addons::is_enabled(Tasks::ID),
        "{}",
        tr("Enable Todo first")
    );
    Ok(())
}

fn store(root: Option<&Path>, editing: bool) -> Result<Connection> {
    // Recheck on commit: Todo might have been disabled while editing.
    enabled()?;
    let profile = root.and_then(Path::parent).context("No local profile")?;
    let path = profile.join(Tasks::ID);
    if editing {
        ensure!(
            path.join("local.sqlite3").is_file(),
            "{}",
            tr("Todo unavailable; press r to retry")
        );
    }
    open(&path, Tasks::SCHEMA)
}

pub(super) fn save(root: Option<&Path>, key: Option<Key>, text: &str) -> Result<()> {
    let db = store(root, key.is_some())?;
    Tasks::default().save(&db, key, text)
}

impl<B: Board> Planner<B> {
    pub(super) fn linked_action(&mut self, code: KeyCode) -> Result<bool> {
        let Some(anchor) = self.board.task_anchor() else {
            return Ok(false);
        };
        let row = self.active_index().and_then(|i| self.rows.get(i));
        let (key, mut draft) = if code == KeyCode::Char('+') {
            enabled()?;
            let date = row.and_then(|r| r.date).unwrap_or(anchor);
            let mut text = Draft::new(String::new());
            text.right = format!(" | {date}");
            (None, text)
        } else {
            let Some(row) = row else { return Ok(false) };
            let Some(Schedule::Due(Some(key))) = row.schedule else {
                return Ok(false);
            };
            match code {
                KeyCode::Char(' ') => {
                    let db = store(self.root.as_deref(), true)?;
                    Tasks::default().action(code, Some((&db, key)))?;
                    self.refresh();
                    return Ok(true);
                }
                KeyCode::Char('e') | KeyCode::Enter => {
                    enabled()?;
                    (Some(key), Draft::new(row.draft.clone()))
                }
                _ => return Ok(false),
            }
        };
        draft.form = Form::LinkedTask(key);
        self.mode = Mode::Edit(None, draft);
        self.message.clear();
        self.hits.clear();
        Ok(true)
    }
}

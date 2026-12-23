//! A batch is tied to the currently displayed snapshot, including revisions.
//! No editing, deleting, sorting or changing views while a batch is active.
use super::{Board, KeyCode, Planner, Result};

impl<B: Board> Planner<B> {
    pub(super) fn selection_key(&mut self, code: KeyCode) -> Result<()> {
        let Some(db) = &self.db else { return Ok(()) };
        match code {
            KeyCode::Char(' ') => {
                if let Some(key) = self.rows.get(self.selected).and_then(|row| row.key) {
                    if self.marked.remove(&key.0).is_none() {
                        self.marked.insert(key.0, key);
                    }
                }
            }
            KeyCode::Char('a') => {
                if self.marked.len() == self.rows.len() {
                    self.marked.clear();
                } else {
                    self.marked = self
                        .rows
                        .iter()
                        .filter_map(|r| r.key)
                        .map(|k| (k.0, k))
                        .collect();
                }
            }
            KeyCode::Up => self.select(self.selected.saturating_sub(1)),
            KeyCode::Down => self.select(self.selected + 1),
            KeyCode::Char('D') => {
                let tx = db.unchecked_transaction()?;
                for &key in self.marked.values() {
                    self.board.action(code, Some((&tx, key)))?;
                }
                tx.commit()?;
                let count = self.marked.len();
                self.refresh();
                self.toggled_tasks = count;
                return Ok(());
            }
            _ => return Ok(()),
        }
        self.message.clear();
        Ok(())
    }
}

//! Selection is local to the current filtered list and never survives a vault lock.
use super::*;
use std::collections::BTreeSet;
use std::io::Write;

#[derive(Default)]
pub(super) struct Selection {
    pub marked: BTreeSet<usize>,
    pub anchor: Option<usize>,
}

impl Open {
    pub(super) fn export_indices(&self) -> Vec<usize> {
        if self.selection.marked.is_empty() {
            OtpPane::selected(self).into_iter().collect()
        } else {
            OtpPane::visible(self)
                .into_iter()
                .filter(|id| self.selection.marked.contains(id))
                .collect()
        }
    }

    pub(super) fn select_row(&mut self, row: usize, modifiers: KeyModifiers, right: bool) {
        let visible = OtpPane::visible(self);
        let Some(&id) = visible.get(row) else { return };
        let selection = &mut self.selection;
        if right {
            if !selection.marked.contains(&id) {
                *selection = Selection::default();
            }
        } else if modifiers.contains(KeyModifiers::SHIFT) {
            let anchor =
                (*selection.anchor.get_or_insert(self.cursor.selected)).min(visible.len() - 1);
            selection.marked = visible[anchor.min(row)..=anchor.max(row)]
                .iter()
                .copied()
                .collect();
        } else {
            selection.anchor = Some(row);
            if modifiers.contains(KeyModifiers::CONTROL) {
                if !selection.marked.remove(&id) {
                    selection.marked.insert(id);
                }
            } else {
                selection.marked.clear();
            }
        }
        self.cursor.selected = row;
        self.sync_revealed();
    }

    fn write_export(&self, ids: &[usize]) -> std::io::Result<PathBuf> {
        let dir = self
            .vault
            .path()
            .parent()
            .unwrap_or(Path::new("."))
            .join("exports");
        std::fs::create_dir_all(&dir)?;
        if !std::fs::symlink_metadata(&dir)?.is_dir() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let mut plain = Zeroizing::new(String::new());
        for &id in ids {
            let entry = self
                .vault
                .entries
                .get(id)
                .ok_or(std::io::ErrorKind::InvalidInput)?;
            plain.push_str(&Zeroizing::new(entry.to_uri()));
            plain.push('\n');
        }
        let sealed = self.vault.key().seal(plain.as_bytes());
        let mut file = tempfile::Builder::new()
            .prefix("robotou-otp-")
            .suffix(".json")
            .tempfile_in(dir)?;
        file.write_all(sealed.as_bytes())?;
        file.as_file().sync_all()?;
        Ok(file.keep()?.1)
    }
}

impl OtpPane {
    pub(super) fn begin_export(&mut self) -> bool {
        if self.keyring.otp_reauthentication_required()
            || !self.keyring.is_generation_unlocked(self.seen)
        {
            return false;
        }
        let Some(open) = self.open_mut() else {
            return false;
        };
        if open.prompt.is_some() || open.verifying.is_some() || open.importing.is_some() {
            return false;
        }
        let ids = open.export_indices();
        if ids.is_empty() {
            return false;
        }
        open.clear_revealed();
        open.prompt = Some(Prompt::Export(ids));
        true
    }

    pub(super) fn finish_export(&mut self, ids: &[usize]) {
        if self.keyring.otp_reauthentication_required()
            || !self.keyring.is_generation_unlocked(self.seen)
        {
            return;
        }
        let Some(open) = self.open_mut() else { return };
        if ids.is_empty() || ids != open.export_indices() {
            return;
        }
        match open.write_export(ids) {
            Ok(path) => self.say(t!("Exported to {path}", path = path.display())),
            Err(e) => self.warn(t!("Export failed: {e}", e)),
        }
    }
}

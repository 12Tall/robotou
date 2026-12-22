//! Freeze the selected message identities before starting any background reads.
use super::*;
use crate::agent::{MailBackend, WorkerMailBackend};
use std::io::Write;

pub(super) struct Export {
    generation: u64,
    done: Receiver<anyhow::Result<PathBuf>>,
}

impl MailPane {
    pub(super) fn export_count(&self, open: &Open) -> usize {
        if self.region != MailRegion::List && matches!(open.view, View::Read(_)) {
            return 1;
        }
        Self::message_group(open).map_or(0, |group| group.len())
    }

    pub(super) fn export_selected(&mut self, count: usize) -> bool {
        if self.part != Part::Whole || self.export.is_some() || !self.pane_actions_available() {
            return false;
        }
        let State::Open(open) = &self.state else {
            return false;
        };
        if count == 0 || count != self.export_count(open) {
            self.warn(t!("Selection changed. Open the menu again."));
            return true;
        }
        let mut targets = Vec::new();
        let mut cached = None;
        if let View::Read(r) = &open.view {
            if self.region != MailRegion::List {
                cached = Some(r.raw.clone());
            }
        }
        if cached.is_none() {
            let Some(group) = Self::message_group(open) else {
                return false;
            };
            for (index, _, keys) in group.boxes {
                let Some(account) = open.vault.accounts.get(index) else {
                    return false;
                };
                targets.extend(keys.into_iter().map(|key| (account.address.clone(), key)));
            }
        }
        let generation = self.seen;
        let ring = self.keyring.clone();
        let path = open.vault.path().to_owned();
        let Some(parent) = path.parent() else {
            return false;
        };
        let dir = parent.join("exports");
        let accounts = open
            .vault
            .accounts
            .iter()
            .filter(|a| targets.iter().any(|(address, _)| *address == a.address))
            .cloned()
            .collect();
        let renewed = self.account_renewed_callback();
        let (tx, done) = channel();
        let start = std::thread::Builder::new()
            .name("mail-export".into())
            .spawn(move || {
                let run = || -> anyhow::Result<PathBuf> {
                    let valid = || ring.is_generation_unlocked(generation);
                    anyhow::ensure!(valid(), "{}", tr("locked"));
                    std::fs::create_dir_all(&dir)?;
                    anyhow::ensure!(
                        std::fs::symlink_metadata(&dir)?.is_dir(),
                        "{}",
                        tr("Invalid export folder.")
                    );
                    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
                    if let Some(raw) = cached {
                        file.write_all(&raw)?;
                    } else {
                        let mut backend =
                            WorkerMailBackend::bound(accounts, None, &path, &ring, generation)
                                .with_on_account_renewed(renewed);
                        for (address, key) in targets {
                            anyhow::ensure!(valid(), "{}", tr("locked"));
                            let actual = backend
                                .folder_uid_validity(&address, &key.folder)
                                .map_err(anyhow::Error::msg)?;
                            anyhow::ensure!(
                                key.uid_validity != 0 && actual == Some(key.uid_validity),
                                "{}",
                                tr("Folder changed. Refresh and select again.")
                            );
                            let raw = backend
                                .read_raw_message(&address, &key.folder, key.uid)
                                .map_err(anyhow::Error::msg)?
                                .ok_or_else(|| anyhow::anyhow!(tr("Message unavailable.")))?;
                            if count == 1 {
                                file.write_all(&raw)?;
                            } else {
                                let mut message = Vec::new();
                                append_mbox_message(&mut message, &raw);
                                file.write_all(&message)?;
                            }
                        }
                    }
                    file.as_file().sync_all()?;
                    let suffix = if count == 1 { "eml" } else { "mbox" };
                    let name = file
                        .path()
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .trim_start_matches('.')
                        .to_owned();
                    let dest = dir.join(format!("robotou-mail-{name}.{suffix}"));
                    ring.with_generation(generation, false, || file.persist_noclobber(&dest))
                        .ok_or_else(|| anyhow::anyhow!(tr("locked")))??;
                    Ok(dest)
                };
                let _ = tx.send(run());
            });
        match start {
            Ok(_) => {
                self.export = Some(Export { generation, done });
                self.say(t!("Exporting {count} messages…", count));
            }
            Err(e) => self.warn(t!("Export failed: {detail}", detail = e)),
        }
        true
    }

    pub(super) fn poll_export(&mut self) -> bool {
        let Some(task) = &self.export else {
            return false;
        };
        if !self.keyring.is_generation_unlocked(task.generation) {
            self.export = None;
            return true;
        }
        let result = match task.done.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(e) => Err(anyhow::Error::msg(e)),
            Ok(result) => result,
        };
        self.export = None;
        match result {
            Ok(path) => self.say(t!("Exported to {path}", path = path.display())),
            Err(e) => self.warn(t!("Export failed: {detail}", detail = e)),
        }
        true
    }
}

fn append_mbox_message(mbox: &mut Vec<u8>, raw: &[u8]) {
    mbox.extend_from_slice(b"From robotou@localhost Thu Jan 01 00:00:00 1970\r\n");
    append_mboxrd_message(mbox, raw);
    if !raw.ends_with(b"\n") {
        mbox.extend_from_slice(b"\r\n");
    }
    mbox.extend_from_slice(b"\r\n");
}

fn append_mboxrd_message(out: &mut Vec<u8>, raw: &[u8]) {
    let mut start = 0;
    while start < raw.len() {
        let end = raw[start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(raw.len(), |offset| start + offset + 1);
        let line = &raw[start..end];
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        let content = content.strip_suffix(b"\r").unwrap_or(content);
        let from_offset = content.iter().take_while(|byte| **byte == b'>').count();
        if content[from_offset..].starts_with(b"From ") {
            out.push(b'>');
        }
        out.extend_from_slice(line);
        start = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mboxrd_quoting_round_trips_from_lines_and_existing_quotes() {
        let messages = [
            b"Subject: one\n\nFrom body\n>From quoted\nlast".as_slice(),
            b"Subject: two\r\n\r\n>>From already\r\n".as_slice(),
        ];
        for original in messages {
            let mut quoted = Vec::new();
            append_mboxrd_message(&mut quoted, original);
            let mut restored = Vec::new();
            let mut start = 0;
            while start < quoted.len() {
                let end = quoted[start..]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(quoted.len(), |offset| start + offset + 1);
                let line = &quoted[start..end];
                let content = line.strip_suffix(b"\n").unwrap_or(line);
                let content = content.strip_suffix(b"\r").unwrap_or(content);
                let from_offset = content.iter().take_while(|byte| **byte == b'>').count();
                if from_offset > 0 && content[from_offset..].starts_with(b"From ") {
                    restored.extend_from_slice(&line[1..]);
                } else {
                    restored.extend_from_slice(line);
                }
                start = end;
            }
            assert_eq!(restored, original);
        }
    }
}

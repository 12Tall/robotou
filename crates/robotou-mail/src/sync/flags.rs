//! Last observed flags for local rule previews. Never fetch missing data.
use super::{name, Reply, Request};
use crate::offline::Identity;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Flags {
    pub seen: bool,
    pub starred: bool,
    pub answered: bool,
}
struct Page {
    folder: String,
    epoch: u32,
    rows: BTreeMap<u32, Flags>,
}
#[derive(Default)]
pub(super) struct Pages(VecDeque<Page>);

impl Pages {
    pub(super) fn get(&self, id: &Identity) -> Option<Flags> {
        self.0
            .iter()
            .filter(|p| p.folder == name(&id.folder) && p.epoch == id.epoch)
            .find_map(|p| p.rows.get(&id.uid).copied())
    }

    pub(super) fn observe(&mut self, reply: &Reply, peek: bool) {
        match reply {
            Reply::List {
                folder,
                uid_validity: epoch,
                messages,
                ..
            }
            | Reply::Inbox {
                folder,
                uid_validity: epoch,
                messages,
                ..
            }
            | Reply::Search {
                folder,
                uid_validity: epoch,
                messages,
                ..
            }
            | Reply::Older {
                folder,
                epoch,
                messages,
                ..
            } => {
                let folder = name(folder);
                let rows: BTreeMap<_, _> = messages
                    .iter()
                    .filter(|m| m.uid != 0)
                    .take(512)
                    .map(|m| {
                        (
                            m.uid,
                            Flags {
                                seen: m.seen,
                                starred: m.flagged,
                                answered: m.answered,
                            },
                        )
                    })
                    .collect();
                // Retire overwritten rows even if this page is evicted later.
                self.0.retain_mut(|p| {
                    if p.folder != folder {
                        return true;
                    }
                    if p.epoch != *epoch {
                        return false;
                    }
                    p.rows.retain(|uid, _| !rows.contains_key(uid));
                    !p.rows.is_empty()
                });
                if *epoch != 0 && !rows.is_empty() {
                    self.0.push_front(Page {
                        folder: folder.to_owned(),
                        epoch: *epoch,
                        rows,
                    });
                    self.0.truncate(8);
                }
            }
            Reply::Read {
                folder,
                uid_validity: Some(epoch),
                uid,
                ..
            } if !peek => {
                self.update(folder, *epoch, &[*uid], "\\Seen", true);
            }
            Reply::Done(Request::SetFlag {
                folder,
                uid_validity,
                uids,
                flag,
                on,
                ..
            }) => self.update(folder, *uid_validity, uids, flag, *on),
            Reply::Done(
                Request::Move { folder, .. }
                | Request::Delete { folder, .. }
                | Request::RenameFolder { from: folder, .. }
                | Request::DeleteFolder { name: folder },
            )
            | Reply::FolderEmptied { folder, .. } => self.0.retain(|p| p.folder != name(folder)),
            Reply::Folders(list) => self
                .0
                .retain(|p| list.iter().any(|f| name(&f.name) == p.folder)),
            Reply::Failed { error, .. }
                if error.is_unknown_outcome()
                    || error.is_connection()
                    || matches!(error, crate::MailError::MailboxChanged) =>
            {
                self.0.clear()
            }
            _ => (),
        }
    }

    fn update(&mut self, folder: &str, epoch: u32, uids: &[u32], flag: &str, on: bool) {
        for p in self
            .0
            .iter_mut()
            .filter(|p| p.folder == name(folder) && p.epoch == epoch)
        {
            for uid in uids {
                if let Some(row) = p.rows.get_mut(uid) {
                    match flag {
                        "\\Seen" => row.seen = on,
                        "\\Flagged" => row.starred = on,
                        "\\Answered" => row.answered = on,
                        _ => (),
                    }
                }
            }
        }
    }
}

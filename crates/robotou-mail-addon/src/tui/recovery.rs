//! Local checkpoints are independent of IMAP saves and never grant
//! permission to replace an existing server UID on recovery.
use super::*;
use robotou_mail::offline::{Edit, Listing, Revision};
use std::hash::{DefaultHasher, Hash, Hasher};

#[derive(Default)]
pub(super) struct Checkpoint {
    revision: Option<Revision>,
    pub(super) saving: Option<u64>,
    saved: Option<u64>,
    checked: Option<Instant>,
    failed: bool,
}

impl Compose {
    pub(super) fn fingerprint(&self) -> u64 {
        let mut h = DefaultHasher::new();
        for field in [TO, CC, BCC, SUBJECT, BODY] {
            self.form.get(field).hash(&mut h);
        }
        self.attachments.hash(&mut h);
        for a in &self.inline_attachments {
            a.name.hash(&mut h);
            a.mime.hash(&mut h);
            a.bytes.hash(&mut h);
        }
        h.finish()
    }

    pub(super) fn checkpoint_current(&self) -> bool {
        self.local.saved == Some(self.fingerprint())
    }

    pub(super) fn finish_local(&mut self, worker: &Worker) -> bool {
        if let Some(rev) = &self.local.revision {
            if worker
                .local()
                .and_then(|local| local.discard(rev))
                .is_none()
            {
                return false;
            }
            self.local.revision = None;
        }
        true
    }
}

impl MailPane {
    pub(super) fn save_local(&mut self) {
        if let Some(open) = self.open_mut() {
            if let View::Compose(c) = &mut open.view {
                if c.local.revision.is_none() {
                    c.local.saved = None;
                }
            }
        }
        self.checkpoint(true);
    }

    pub(super) fn checkpoint(&mut self, explicit: bool) -> bool {
        let Some(open) = self.open_mut() else {
            return false;
        };
        let View::Compose(c) = &mut open.view else {
            return false;
        };
        if !explicit
            && c.local
                .checked
                .is_some_and(|t| t.elapsed() < Duration::from_millis(800))
        {
            return false;
        }
        c.local.checked = Some(Instant::now());
        let Some(local) = open.boxes.get(c.account).and_then(|b| b.worker.local()) else {
            return false;
        };
        if !Self::compose_dirty(c) && c.local.revision.is_none() {
            return false;
        }
        let fingerprint = c.fingerprint();
        if c.local.saved == Some(fingerprint) {
            if explicit && c.local.revision.is_some() {
                self.say(t!("Saved locally"));
            }
            return false;
        }
        let result = Edit::capture(&Self::compose_draft(c))
            .and_then(|edit| local.save(c.local.revision.as_ref(), edit));
        if let Some(revision) = result {
            c.local.revision = Some(revision);
            c.local.saved = Some(fingerprint);
            c.local.failed = false;
            self.say(t!("Saved locally"));
        } else {
            if c.local.failed && !explicit {
                return false;
            }
            c.local.failed = true;
            self.warn(t!("Local save failed. Check storage, attachments or a newer revision. Keep this editor open."));
        }
        true
    }

    pub(super) fn recover(&mut self, revision: Revision) {
        let Some(open) = self.open_mut() else { return };
        let index = open.current;
        let Some(local) = open.boxes.get(index).and_then(|b| b.worker.local()) else {
            return;
        };
        let Some(draft) = local.read(&revision).and_then(Edit::into_draft) else {
            self.warn(t!("Local draft unavailable or changed. Reopen the list."));
            return;
        };
        self.compose(index, draft, None);
        if let Some(open) = self.open_mut() {
            if let View::Compose(c) = &mut open.view {
                c.local.saved = Some(c.fingerprint());
                c.local.revision = Some(revision);
            }
        }
        self.say(t!(
            "Recovered as a new message. Check Drafts and Sent before sending."
        ));
    }
}

pub(super) fn draft_rows(items: &[Listing]) -> Vec<Line<'static>> {
    items
        .iter()
        .map(|d| {
            let date = &d.date;
            Line::raw(format!("{date} · 📎 {} · {}", d.files, d.subject))
        })
        .collect()
}

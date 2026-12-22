//! Narrow interface for the workspace agent. Never reopen a vault, fetch a
//! message, expose an attachment, or change the reader's current selection.
use super::*;

impl MailPane {
    fn workspace_account(&self) -> Option<(&Open, &Mailbox, &str)> {
        let State::Open(open) = &self.state else {
            return None;
        };
        if self.part != Part::Whole || !self.keyring.is_generation_unlocked(self.seen) {
            return None;
        }
        let account = open.vault.accounts.get(open.current)?;
        let b = open.boxes.get(open.current)?;
        Some((open, b, &account.address))
    }
}
impl robotou_core::pane::AgentMailbox for MailPane {
    fn workspace_titles(&self, query: &str) -> Option<Vec<(u32, String, i64)>> {
        let (_, b, _) = self.workspace_account()?;
        let query = query.to_lowercase();
        Some(
            b.messages
                .iter()
                .filter(|m| m.subject.to_lowercase().contains(&query))
                .take(50)
                .map(|m| (m.uid, m.subject.clone(), m.date))
                .collect(),
        )
    }

    /// Identity and content are borrowed only during local review and dispatch.
    fn workspace_body(&self, uid: Option<i64>) -> Option<robotou_core::pane::AgentMessage<'_>> {
        let (open, b, address) = self.workspace_account()?;
        let reading = self.current_reading()?;
        if reading.account != open.current
            || reading.folder != b.folder
            || reading.uid_validity != b.uid_validity
            || uid.is_some_and(|id| id != i64::from(reading.uid))
        {
            return None;
        }
        Some(robotou_core::pane::AgentMessage {
            account: address,
            folder: &reading.folder,
            epoch: reading.uid_validity,
            uid: reading.uid,
            subject: &reading.message.subject,
            body: &reading.message.text,
        })
    }

    /// Resolve the actual envelope twice, once for the review and again for dispatch.
    fn workspace_envelope(&self, to: &str) -> Option<(&str, u64, Vec<String>)> {
        let (open, b, address) = self.workspace_account()?;
        if open.confirm.is_some()
            || !b
                .worker
                .matches_snapshot(&open.vault.accounts[open.current])
        {
            return None;
        }
        let draft = Draft {
            to: to.to_owned(),
            ..Draft::default()
        };
        Some((address, self.seen, draft.recipients().ok()?))
    }

    /// Detached replies must never complete an unrelated composer. Keep the
    /// ordinary encrypted outbox, undo delay and delivery-status tracking.
    fn workspace_send(&self, to: &str, subject: &str, body: &str) -> Option<String> {
        let (_, b, _) = self.workspace_account()?;
        self.workspace_envelope(to)?;
        let draft = Draft {
            to: to.into(),
            subject: subject.into(),
            body: body.into(),
            ..Draft::default()
        };
        let (tx, _rx) = std::sync::mpsc::channel();
        b.worker
            .submit(&draft, b.folder_with(Role::Sent), None, Some(tx))
            .map(|ticket| ticket.id().to_owned())
    }
}

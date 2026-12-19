use super::*;

impl Imap {
    // Resolve the end of the mailbox independently of the size or completeness
    // of the UI page. Some servers do not advertise UIDNEXT.
    pub(crate) fn rule_floor(&mut self, epoch: u32) -> Result<u32, MailError> {
        let mailbox = self.session.select("INBOX").map_err(imap_err("SELECT"))?;
        self.selected = Some(("INBOX".into(), mailbox.uid_validity.unwrap_or_default()));
        if mailbox.uid_validity != Some(epoch) {
            return Err(MailError::MailboxChanged);
        }
        if let Some(uid) = mailbox.uid_next.and_then(|n| n.checked_sub(1)) {
            return Ok(uid);
        }
        if mailbox.exists == 0 {
            return Ok(0);
        }
        let data = self
            .session
            .fetch(mailbox.exists.to_string(), "(UID)")
            .map_err(imap_err("FETCH"))?;
        let high = data
            .iter()
            .find(|f| f.message == mailbox.exists)
            .and_then(|f| f.uid)
            .filter(|uid| *uid != 0);
        high.ok_or(MailError::MailboxChanged)
    }

    // Require an exact, complete UID response. Never classify a truncated MIME prefix.
    pub(crate) fn rule_message(
        &mut self,
        epoch: u32,
        uid: u32,
        size: u32,
    ) -> Result<Option<(Vec<u8>, crate::sync::Flags)>, MailError> {
        self.require_uid_validity("INBOX", epoch)?;
        let data = self
            .session
            .uid_fetch(
                uid.to_string(),
                format!("(UID FLAGS RFC822.SIZE BODY.PEEK[]<0.{size}>)"),
            )
            .map_err(imap_err("FETCH"))?;
        let mut rows = data
            .iter()
            .filter(|r| r.uid == Some(uid) && r.body().is_some());
        let Some(r) = rows.next() else {
            return Ok(None);
        };
        let flags = r.flags();
        if rows.next().is_some()
            || r.size != Some(size)
            || flags
                .iter()
                .any(|f| matches!(f, Flag::Deleted | Flag::Draft))
        {
            return Ok(None);
        }
        let Some(body) = r.body().filter(|b| b.len() == size as usize) else {
            return Ok(None);
        };
        Ok(Some((
            body.to_vec(),
            crate::sync::Flags {
                seen: flags.contains(&Flag::Seen),
                starred: flags.contains(&Flag::Flagged),
                answered: flags.contains(&Flag::Answered),
            },
        )))
    }

    // Background moves must be one native operation. No COPY/DELETE fallback.
    pub(crate) fn rule_destination(&mut self, shown: &str) -> Result<Option<String>, MailError> {
        if !self
            .session
            .capabilities()
            .map_err(imap_err("CAPABILITY"))?
            .has_str("MOVE")
        {
            return Ok(None);
        }
        let mut matches = self.folders()?.into_iter().filter(|f| f.shown == shown);
        let Some(f) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some()
            || f.name.eq_ignore_ascii_case("INBOX")
            || f.name.chars().any(char::is_control)
            || !matches!(f.role, None | Some(Role::Archive))
        {
            return Ok(None);
        }
        Ok(Some(f.name))
    }
    pub(crate) fn rule_move(&mut self, uid: u32, target: &str) -> Result<(), MailError> {
        self.session
            .uid_mv(uid.to_string(), target)
            .map_err(imap_mutation_err("MOVE"))
    }
}

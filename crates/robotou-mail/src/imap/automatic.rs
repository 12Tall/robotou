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

// IMAP4rev1 mailbox names use modified UTF-7, including the special literal ampersand.
fn mailbox_component(text: &str) -> String {
    use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
    let mut out = String::new();
    let mut bytes = Vec::new();
    let flush = |out: &mut String, bytes: &mut Vec<u8>| {
        if !bytes.is_empty() {
            out.push('&');
            out.push_str(&STANDARD_NO_PAD.encode(&*bytes).replace('/', ","));
            out.push('-');
            bytes.clear();
        }
    };
    for c in text.chars() {
        if c.is_ascii() {
            flush(&mut out, &mut bytes);
            out.push(c);
            if c == '&' {
                out.push('-')
            }
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                bytes.extend_from_slice(&unit.to_be_bytes());
            }
        }
    }
    flush(&mut out, &mut bytes);
    out
}

fn filing_target(folders: &[Folder], shown: &str) -> Result<(String, bool), MailError> {
    let invalid = || MailError::Imap("unsafe or ambiguous category folder".into());
    if shown.chars().any(char::is_control)
        || shown.eq_ignore_ascii_case("INBOX")
        || shown
            .split('/')
            .any(|v| v.trim().is_empty() || matches!(v, "." | ".."))
    {
        return Err(invalid());
    }
    let mut matches = folders.iter().filter(|f| f.shown == shown);
    if let Some(f) = matches.next() {
        if matches.next().is_some()
            || !matches!(f.role, None | Some(Role::Archive))
            || f.name.eq_ignore_ascii_case("INBOX")
        {
            return Err(invalid());
        }
        return Ok((f.name.clone(), false));
    }
    let sep = folders
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case("INBOX"))
        .or_else(|| folders.first())
        .and_then(|f| f.delimiter.as_deref())
        .filter(|s| !s.is_empty());
    if (shown.contains('/') && sep.is_none())
        || sep.is_some_and(|d| d != "/" && shown.contains(d))
        || !matches!(role_by_name(shown, shown), None | Some(Role::Archive))
    {
        return Err(invalid());
    }
    let wire = shown
        .split('/')
        .map(mailbox_component)
        .collect::<Vec<_>>()
        .join(sep.unwrap_or("/"));
    Ok((wire, true))
}

impl Imap {
    pub(crate) fn ensure_filing_target(&mut self, shown: &str) -> Result<String, MailError> {
        let (name, missing) = filing_target(&self.folders()?, shown)?;
        if missing {
            self.create_folder(&name)?;
            let (verified, still_missing) = filing_target(&self.folders()?, shown)?;
            if still_missing || verified != name {
                return Err(MailError::MailboxChanged);
            }
        }
        Ok(name)
    }
}

#[test]
fn category_folder_resolves_server_names_and_encodes_missing_names() {
    let folder = Folder {
        name: "INBOX".into(),
        shown: "INBOX".into(),
        delimiter: Some(".".into()),
        role: None,
        special_use: false,
    };
    let list = &[folder];
    assert_eq!(
        filing_target(list, "项目/财务 & A").unwrap(),
        (
            format!(
                "{}.{}",
                mailbox_component("项目"),
                mailbox_component("财务 & A")
            ),
            true
        )
    );
    assert_eq!(utf7_decode(&mailbox_component("财务 & A")), "财务 & A");
    for bad in ["INBOX", "Trash", "a//b", "a.b", "a\nb"] {
        assert!(filing_target(list, bad).is_err())
    }
    let folder = Folder {
        name: "Projects.Work".into(),
        shown: "Projects/Work".into(),
        delimiter: Some(".".into()),
        role: None,
        special_use: false,
    };
    assert_eq!(
        filing_target(&[folder], "Projects/Work").unwrap(),
        ("Projects.Work".into(), false)
    );
}

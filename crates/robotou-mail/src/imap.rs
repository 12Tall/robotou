//! Reading mail over IMAP: folders, the newest messages of a folder, a whole message, flags,
//! deleting (to the trash) and keeping sent mail.

mod automatic;
mod idle;
use idle::{Gate, Wire};
use std::cell::Cell;
use std::io::{Read, Write};
use std::net::TcpStream;

use imap::types::Flag;
use imap_proto::{BodyStructure, NameAttribute, UidSetMember};

use crate::message::{
    matches_summary, preview, summary_with_date_fallback, MessagePreview, SearchFilter, Summary,
};
use crate::net::{self, Security, Server, Stream};
use crate::{Credentials, MailError};

/// Maximum RFC 5322 prefix fetched per visible/search-result message for its real body preview.
/// This is deliberately small and uses `BODY.PEEK` so list rendering neither marks mail read nor
/// downloads whole large messages or attachments.
const PREVIEW_PREFIX_BYTES: usize = 24 * 1024;
const SEARCH_FETCH_BATCH: usize = 100;
const SEARCH_MAX_BATCHES: usize = 3;
const SEARCH_CANDIDATE_FACTOR: usize = 4;

/// What a folder is for, from the server's SPECIAL-USE marks or its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Inbox,
    Drafts,
    Sent,
    Archive,
    Junk,
    Trash,
}

/// A folder (mailbox).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// The name as the server has it (modified UTF-7), for commands.
    pub name: String,
    /// The name shown: decoded, with `/` between levels.
    pub shown: String,
    /// The server hierarchy delimiter, or `None` when hierarchy is unsupported.
    pub delimiter: Option<String>,
    /// Whether `role` came from an authoritative SPECIAL-USE attribute.
    pub special_use: bool,
    pub role: Option<Role>,
}

/// The XOAUTH2 answer: the token the first time, nothing after (the server then reports why
/// it refused).
struct XOAuth2 {
    response: zeroize::Zeroizing<String>,
    sent: Cell<bool>,
}

impl imap::Authenticator for XOAuth2 {
    type Response = String;
    fn process(&self, _challenge: &[u8]) -> String {
        if self.sent.replace(true) {
            String::new()
        } else {
            self.response.to_string()
        }
    }
}

/// An IMAP session, signed in.
pub struct Imap {
    pub(crate) contacts: std::sync::Weak<crate::contacts::Book>,
    session: imap::Session<Wire>,
    gate: Gate,
    idle_capable: Option<bool>,
    selected: Option<(String, u32)>,
}

fn imap_err(what: &str) -> impl FnOnce(imap::Error) -> MailError + '_ {
    move |e| match e {
        imap::Error::Io(error) => MailError::Io(format!("IMAP {what}: {error}")),
        imap::Error::ConnectionLost | imap::Error::Bye(_) => {
            MailError::Io(format!("IMAP {what}: {e}"))
        }
        _ => MailError::Imap(format!("{what}: {e}")),
    }
}

/// Maps errors after a mutating command may have reached the server. A NO/BAD response or local
/// validation error is definitive; missing, malformed, and transport-level completions are not.
fn imap_mutation_err(what: &str) -> impl FnOnce(imap::Error) -> MailError + '_ {
    move |e| match e {
        imap::Error::No(_) | imap::Error::Bad(_) | imap::Error::Validate(_) => {
            MailError::Imap(format!("{what}: {e}"))
        }
        _ => MailError::ImapOutcomeUncertain(format!("{what}: {e}")),
    }
}

fn partial_mutation_err(step: &str, error: MailError) -> MailError {
    MailError::ImapMutationPartiallyCompleted(format!("{step}: {error}"))
}

/// Reads one line, a byte at a time, so nothing past it is taken from the socket (the TLS
/// handshake follows STARTTLS's answer).
fn read_line(tcp: &mut TcpStream) -> std::io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\n") {
        if tcp.read(&mut byte)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        line.push(byte[0]);
        if line.len() > 8192 {
            return Err(std::io::Error::other("line too long"));
        }
    }
    Ok(String::from_utf8_lossy(&line).trim_end().to_string())
}

impl Imap {
    /// Connects to `server` and signs in.
    pub fn connect(server: &Server, credentials: &Credentials) -> Result<Self, MailError> {
        let io = |e: std::io::Error| MailError::Io(format!("{server}: {e}"));
        let mut tcp = net::tcp(server).map_err(io)?;
        let gate = Gate::default();
        let client = match server.security {
            Security::Tls => {
                let mut c =
                    imap::Client::new(Wire::new(net::tls(tcp, &server.host).map_err(io)?, &gate));
                c.read_greeting().map_err(imap_err("greeting"))?;
                c
            }
            Security::Plain => {
                let mut c = imap::Client::new(Wire::new(Stream::Plain(tcp), &gate));
                c.read_greeting().map_err(imap_err("greeting"))?;
                c
            }
            Security::StartTls => {
                read_line(&mut tcp).map_err(io)?;
                tcp.write_all(b"s0 STARTTLS\r\n").map_err(io)?;
                loop {
                    let line = read_line(&mut tcp).map_err(io)?;
                    if let Some(rest) = line.strip_prefix("s0 ") {
                        if !rest.to_ascii_uppercase().starts_with("OK") {
                            return Err(MailError::Imap(format!("STARTTLS refused: {rest}")));
                        }
                        break;
                    }
                }
                imap::Client::new(Wire::new(net::tls(tcp, &server.host).map_err(io)?, &gate))
            }
        };
        let session = match credentials {
            Credentials::Password { user, password } => client.login(user, password.as_str()),
            Credentials::Token { user, token } => {
                // The capabilities are not checked first: the server's refusal says more than a
                // missing AUTH=XOAUTH2 would.
                client.authenticate(
                    "XOAUTH2",
                    &XOAuth2 {
                        response: crate::oauth::xoauth2(user, token),
                        sent: Cell::new(false),
                    },
                )
            }
        }
        .map_err(|(e, _)| MailError::SignIn(format!("IMAP {}: {e}", server.host)))?;
        Ok(Self {
            session,
            gate,
            idle_capable: None,
            contacts: std::sync::Weak::new(),
            selected: None,
        })
    }

    // Set the deadline on the actual reader. Changing a cloned handle's
    // timeout after login did not bound the CREATE read on Windows.
    #[cfg(test)]
    pub(super) fn test_session_with_deadline(
        server: &Server,
        timeout: std::time::Duration,
    ) -> Self {
        assert_eq!(server.host, "127.0.0.1");
        let socket = net::tcp(server).unwrap();
        socket.set_read_timeout(Some(timeout)).unwrap();
        let gate = Gate::default();
        let mut client = imap::Client::new(Wire::new(Stream::Plain(socket), &gate));
        client.read_greeting().unwrap();
        let session = client.login("me@example.com", "pw").unwrap();
        Self {
            session,
            gate,
            idle_capable: None,
            contacts: std::sync::Weak::new(),
            selected: None,
        }
    }

    /// Every folder that can hold mail: the inbox first, then by role, then by name.
    pub fn folders(&mut self) -> Result<Vec<Folder>, MailError> {
        let names = self
            .session
            .list(Some(""), Some("*"))
            .map_err(imap_err("LIST"))?;
        let mut out: Vec<Folder> = names
            .iter()
            .filter(|n| {
                !n.attributes().contains(&NameAttribute::NoSelect)
                    && !n.attributes().iter().any(|attribute| {
                        format!("{attribute:?}")
                            .to_ascii_lowercase()
                            .contains("nonexistent")
                    })
            })
            .map(|n| {
                let delimiter = n.delimiter();
                let decoded = utf7_decode(n.name());
                let shown = match delimiter {
                    Some("/") | None => decoded,
                    Some(delimiter) => decoded.replace(delimiter, "/"),
                };
                let marked = n.attributes().iter().find_map(|a| match a {
                    NameAttribute::Sent => Some(Role::Sent),
                    NameAttribute::Trash => Some(Role::Trash),
                    NameAttribute::Drafts => Some(Role::Drafts),
                    NameAttribute::Junk => Some(Role::Junk),
                    NameAttribute::Archive => Some(Role::Archive),
                    _ => None,
                });
                Folder {
                    role: marked.or_else(|| role_by_name(n.name(), &shown)),
                    name: n.name().to_string(),
                    shown,
                    delimiter: delimiter.map(str::to_string),
                    special_use: marked.is_some(),
                }
            })
            .collect();
        // Some servers keep deleted mailboxes in LIST as `\\NonExistent`. Others expose
        // provider-internal mailboxes below Trash/Deleted Items. The former are filtered above;
        // hide the latter while keeping the actual Trash mailbox visible and usable.
        let trash_roots: Vec<(String, String)> = out
            .iter()
            .filter(|folder| folder.special_use && folder.role == Some(Role::Trash))
            .filter_map(|folder| Some((folder.name.clone(), folder.delimiter.clone()?)))
            .collect();
        out.retain(|folder| {
            !trash_roots.iter().any(|(trash, delimiter)| {
                folder.name != *trash
                    && folder
                        .name
                        .strip_prefix(trash)
                        .is_some_and(|rest| rest.starts_with(delimiter))
            })
        });
        if let Some(book) = self.contacts.upgrade() {
            book.set_folders(contact_folders(&out));
        }
        // One folder per role: a marked one over one named like it.
        let mut seen = Vec::new();
        for f in &mut out {
            if let Some(role) = f.role {
                if seen.contains(&role) && !f.special_use {
                    f.role = None;
                } else {
                    seen.push(role);
                }
            }
        }
        out.sort_by(|a, b| {
            (a.role.is_none(), a.role, a.shown.to_lowercase()).cmp(&(
                b.role.is_none(),
                b.role,
                b.shown.to_lowercase(),
            ))
        });
        Ok(out)
    }

    fn select(&mut self, folder: &str) -> Result<(u32, u32), MailError> {
        let mailbox = self.session.select(folder).map_err(imap_err("SELECT"))?;
        let uid_validity = mailbox.uid_validity.unwrap_or(0);
        self.selected = Some((folder.to_string(), uid_validity));
        Ok((mailbox.exists, uid_validity))
    }

    fn ensure_selected(&mut self, folder: &str) -> Result<u32, MailError> {
        if let Some((ref current, uid_validity)) = self.selected {
            if current == folder {
                return Ok(uid_validity);
            }
        }
        Ok(self.select(folder)?.1)
    }

    /// Returns the `UIDVALIDITY` observed when `folder` was selected, if currently selected.
    pub fn selected_uid_validity(&self, folder: &str) -> Option<u32> {
        self.selected
            .as_ref()
            .filter(|(name, v)| name == folder && *v != 0)
            .map(|(_, v)| *v)
    }

    /// Refuses a queued mutation when the mailbox has been replaced since its rows were listed.
    pub fn require_uid_validity(&mut self, folder: &str, expected: u32) -> Result<(), MailError> {
        let (_, current) = self.select(folder)?;
        if current != expected {
            return Err(MailError::MailboxChanged);
        }
        Ok(())
    }

    /// The newest `count` messages of `folder`, newest first, and how many it holds.
    pub fn list(
        &mut self,
        folder: &str,
        count: u32,
    ) -> Result<(Vec<Summary>, u32, u32), MailError> {
        let (exists, uid_validity) = self.select(folder)?;
        self.selected_page(count, exists, uid_validity)
    }

    fn learn_headers(&self, rows: &imap::types::Fetches) {
        let Some(book) = self.contacts.upgrade() else {
            return;
        };
        let Some((folder, _)) = &self.selected else {
            return;
        };
        if !book.allowed(folder) {
            return;
        }
        let now = chrono::Utc::now().timestamp();
        book.learn(
            rows.iter()
                .filter(|f| {
                    f.uid.is_some()
                        && !f
                            .flags()
                            .iter()
                            .any(|flag| matches!(flag, Flag::Deleted | Flag::Draft))
                })
                .flat_map(|f| {
                    let time = f.internal_date().map_or(0, |d| d.timestamp().min(now));
                    crate::message::contact_headers(f.header().unwrap_or_default())
                        .into_iter()
                        .map(move |m| (m, time))
                }),
            false,
        );
    }

    fn selected_page(
        &mut self,
        count: u32,
        exists: u32,
        uid_validity: u32,
    ) -> Result<(Vec<Summary>, u32, u32), MailError> {
        if exists == 0 || count == 0 {
            return Ok((Vec::new(), exists, uid_validity));
        }
        let first = exists.saturating_sub(count - 1).max(1);
        let fetches = self
            .session
            .fetch(
                format!("{first}:{exists}"),
                "(UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER])",
            )
            .map_err(imap_err("FETCH"))?;
        let mut out = summaries_from_fetches(&fetches);
        self.learn_headers(&fetches);
        self.populate_previews(&mut out);
        Ok((out, exists, uid_validity))
    }

    /// Page strictly below a UID. Sequence numbers are short-lived hints, not
    /// cursors: resolve the anchor again after SELECT. If it was expunged,
    /// a binary search costs at most 32 single-UID probes even for sparse mail.
    pub(crate) fn older(
        &mut self,
        folder: &str,
        epoch: u32,
        before: u32,
    ) -> Result<(Vec<Summary>, u32, bool), MailError> {
        let (total, validity) = self.select(folder)?;
        if epoch == 0 || epoch != validity || before == 0 {
            return Err(MailError::MailboxChanged);
        }
        if total == 0 || before == 1 {
            return Ok((vec![], total, false));
        }
        let unstable = || MailError::Imap("Mailbox changed during pagination; retry".into());
        let anchor = self
            .session
            .uid_fetch(before.to_string(), "(UID)")
            .map_err(imap_err("UID FETCH"))?;
        let end = if let Some(row) = anchor.iter().find(|r| r.uid == Some(before)) {
            row.message.checked_sub(1).ok_or_else(unstable)?
        } else {
            let (mut lo, mut hi) = (0, total);
            while lo < hi {
                let mid = hi - (hi - lo) / 2;
                let probe = self
                    .session
                    .fetch(mid.to_string(), "(UID)")
                    .map_err(imap_err("FETCH"))?;
                let uid = probe
                    .iter()
                    .find(|f| f.message == mid)
                    .and_then(|r| r.uid)
                    .filter(|&u| u > 0)
                    .ok_or_else(unstable)?;
                if uid < before {
                    lo = mid
                } else {
                    hi = mid - 1
                }
            }
            lo
        };
        if end == 0 {
            return Ok((vec![], total, false));
        }
        let first = end.saturating_sub(49).max(1);
        let ids = self
            .session
            .fetch(format!("{first}:{end}"), "(UID)")
            .map_err(imap_err("FETCH"))?;
        let mut keys = ids
            .iter()
            .filter(|f| (first..=end).contains(&f.message))
            .map(|f| (f.message, f.uid.unwrap_or(0)))
            .collect::<Vec<_>>();
        keys.sort_unstable();
        if keys.len() != (end - first + 1) as usize
            || keys.iter().any(|(_, u)| *u == 0 || *u >= before)
            || keys
                .windows(2)
                .any(|w| w[0].0 == w[1].0 || w[0].1 >= w[1].1)
        {
            return Err(unstable());
        }
        let uids: Vec<_> = keys.into_iter().map(|(_, uid)| uid).collect();
        let rows = self
            .session
            .uid_fetch(
                uid_set(&uids),
                "(UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER])",
            )
            .map_err(imap_err("UID FETCH"))?;
        let mut out = summaries_from_fetches(&rows);
        if rows.iter().any(|r| r.header().is_none())
            || !out.iter().map(|m| m.uid).eq(uids.into_iter().rev())
        {
            return Err(unstable());
        }
        self.learn_headers(&rows);
        self.populate_previews(&mut out);
        Ok((out, total, first > 1))
    }

    /// Background-only reconciliation. Sequence numbers select the live page;
    /// immutable data is reused strictly by nonzero (UIDVALIDITY, UID).
    pub(crate) fn refresh_page(
        &mut self,
        folder: &str,
        count: u32,
        epoch: u32,
        previous: &[Summary],
    ) -> Result<(Vec<Summary>, u32, u32), MailError> {
        let (total, validity) = self.select(folder)?;
        if total == 0 || count == 0 {
            return Ok((Vec::new(), total, validity));
        }
        if validity == 0 || validity != epoch {
            return self.selected_page(count, total, validity);
        }
        let first = total.saturating_sub(count - 1).max(1);
        let flags = self
            .session
            .fetch(format!("{first}:{total}"), "(UID FLAGS RFC822.SIZE)")
            .map_err(imap_err("FETCH"))?;
        // Incomplete pages or duplicate rows do not establish removals.
        let mut page = Vec::new();
        let mut missing = Vec::new();
        let mut ids = std::collections::HashSet::new();
        let mut sequences = std::collections::HashSet::new();
        for f in flags.iter() {
            let (Some(uid), Some(size)) = (f.uid, f.size) else {
                return self.list(folder, count);
            };
            if uid == 0
                || !(first..=total).contains(&f.message)
                || !ids.insert(uid)
                || !sequences.insert(f.message)
            {
                return self.list(folder, count);
            }
            if let Some(old) = previous.iter().find(|m| {
                m.uid == uid
                    && m.size == size
                    && m.preview.state != crate::message::PreviewState::Error
            }) {
                let mut item = old.clone();
                item.seen = f.flags().contains(&Flag::Seen);
                item.flagged = f.flags().contains(&Flag::Flagged);
                item.answered = f.flags().contains(&Flag::Answered);
                page.push(item);
            } else {
                missing.push(uid);
            }
        }
        if ids.len() != total.min(count) as usize {
            return self.list(folder, count);
        }
        if !missing.is_empty() {
            let fetched = self
                .session
                .uid_fetch(
                    uid_set(&missing),
                    "(UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER])",
                )
                .map_err(imap_err("FETCH"))?;
            let mut new = summaries_from_fetches(&fetched);
            let mut needed: std::collections::HashSet<_> = missing.into_iter().collect();
            if fetched.iter().any(|f| f.header().is_none())
                || !new.iter().all(|m| needed.remove(&m.uid))
                || !needed.is_empty()
            {
                return self.list(folder, count);
            }
            self.learn_headers(&fetched);
            self.populate_previews(&mut new);
            page.extend(new);
        }
        page.sort_by_key(|m| std::cmp::Reverse(m.uid));
        Ok((page, total, validity))
    }

    /// Searches `folder` with `filter`, returning up to `limit` newest matching summaries,
    /// total matches, the folder's `UIDVALIDITY`, and whether bounded local filtering stopped
    /// before the complete candidate set was examined.
    pub fn search(
        &mut self,
        folder: &str,
        filter: &SearchFilter,
        limit: u32,
    ) -> Result<(Vec<Summary>, u32, u32, bool, u32), MailError> {
        if filter.is_empty() {
            return self
                .list(folder, limit)
                .map(|(messages, total, validity)| (messages, total, validity, false, total));
        }
        let (exists, uid_validity) = self.select(folder)?;
        if exists == 0 {
            return Ok((Vec::new(), 0, uid_validity, false, 0));
        }

        let query_text = non_empty_trimmed(&filter.query);
        let from_text = filter.from.as_deref().and_then(non_empty_trimmed);
        let subject_text = filter.subject.as_deref().and_then(non_empty_trimmed);
        let has_non_ascii = [query_text, from_text, subject_text]
            .into_iter()
            .flatten()
            .any(|s| !s.is_ascii());

        let capabilities = self.session.capabilities().ok();
        let literal_limit = if has_non_ascii {
            match capabilities.as_ref() {
                Some(caps) if caps.has_str("LITERAL+") => Some(usize::MAX),
                Some(caps) if caps.has_str("LITERAL-") => Some(4096),
                _ => None,
            }
        } else {
            None
        };
        let supports_sort = capabilities
            .as_ref()
            .is_some_and(|caps| caps.has_str("SORT"));

        let (primary_criteria, used_charset, used_text) = build_search_criteria(
            filter,
            query_text,
            from_text,
            subject_text,
            has_non_ascii,
            literal_limit,
            true,
        );

        let mut needs_local_filter = false;
        let mut server_date_ordered = false;
        let primary_result: Result<Vec<u32>, imap::Error> =
            if supports_sort && !filter.has_attachment {
                use imap::extensions::sort::{SortCharset, SortCriterion};
                let date = SortCriterion::Date;
                let criteria = [SortCriterion::Reverse(&date)];
                let query = primary_criteria
                    .strip_prefix("CHARSET UTF-8 ")
                    .unwrap_or(&primary_criteria);
                let charset = if used_charset {
                    SortCharset::Utf8
                } else {
                    SortCharset::UsAscii
                };
                match self.session.uid_sort(&criteria, charset, query) {
                    Ok(uids) => {
                        server_date_ordered = true;
                        Ok(uids.into_iter().collect())
                    }
                    Err(_) => self
                        .session
                        .uid_search(&primary_criteria)
                        .map(|set| set.into_iter().collect()),
                }
            } else {
                self.session
                    .uid_search(&primary_criteria)
                    .map(|set| set.into_iter().collect())
            };
        let mut uids: Vec<u32> = match primary_result {
            Ok(set) => set.into_iter().collect(),
            Err(err) => {
                let mail_err = imap_err("SEARCH")(err);
                if mail_err.is_connection() {
                    return Err(mail_err);
                }
                // Graceful fallback when server rejects CHARSET UTF-8, TEXT, or OR.
                let mut fallback_uids = None;
                if used_charset || used_text {
                    let ascii_query = query_text.filter(|s| s.is_ascii());
                    let ascii_from = from_text.filter(|s| s.is_ascii());
                    let ascii_subject = subject_text.filter(|s| s.is_ascii());
                    let (header_criteria, _, _) = build_search_criteria(
                        filter,
                        ascii_query,
                        ascii_from,
                        ascii_subject,
                        false,
                        None,
                        false,
                    );
                    if header_criteria != primary_criteria {
                        match self.session.uid_search(&header_criteria) {
                            Ok(set) => {
                                needs_local_filter = true;
                                fallback_uids = Some(set.into_iter().collect());
                            }
                            Err(err2) => {
                                let mail_err2 = imap_err("SEARCH")(err2);
                                if mail_err2.is_connection() {
                                    return Err(mail_err2);
                                }
                            }
                        }
                    }
                }
                match fallback_uids {
                    Some(found) => found,
                    None => {
                        let flag_criteria = flag_only_criteria(filter);
                        let set = self
                            .session
                            .uid_search(&flag_criteria)
                            .map_err(imap_err("SEARCH"))?;
                        needs_local_filter = true;
                        set.into_iter().collect()
                    }
                }
            }
        };

        if !server_date_ordered {
            uids.sort_unstable_by(|a, b| b.cmp(a));
        }
        if uids.is_empty() {
            return Ok((Vec::new(), 0, uid_validity, false, 0));
        }

        let total = uids.len() as u32;
        if limit == 0 {
            return Ok((Vec::new(), total, uid_validity, false, 0));
        }
        let mut candidate_limit = (limit as usize)
            .saturating_mul(SEARCH_CANDIDATE_FACTOR)
            .max(SEARCH_FETCH_BATCH.min(uids.len()))
            .min(SEARCH_FETCH_BATCH * SEARCH_MAX_BATCHES)
            .min(uids.len());
        if server_date_ordered && !filter.has_attachment && !needs_local_filter {
            candidate_limit = (limit as usize).min(uids.len());
        }
        let candidates = &uids[..candidate_limit];
        let mut results = Vec::new();
        let mut total_matches = if needs_local_filter || filter.has_attachment {
            0
        } else {
            total
        };
        for chunk in candidates
            .chunks(SEARCH_FETCH_BATCH)
            .take(SEARCH_MAX_BATCHES)
        {
            let fetches = self
                .session
                .uid_fetch(
                    uid_set(chunk),
                    "(UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER])",
                )
                .map_err(imap_err("FETCH"))?;
            let summaries = summaries_from_fetches(&fetches);
            if server_date_ordered {
                // FETCH order is independent of SORT. Keep the exact order of the capped page.
                let mut by_uid: std::collections::HashMap<_, _> =
                    summaries.into_iter().map(|item| (item.uid, item)).collect();
                results.extend(chunk.iter().filter_map(|uid| by_uid.remove(uid)));
                continue;
            }
            for item in summaries {
                let keep = if needs_local_filter {
                    matches_summary(&item, filter)
                } else if filter.has_attachment {
                    item.has_attachments
                } else {
                    true
                };
                if keep {
                    if needs_local_filter || filter.has_attachment {
                        total_matches = total_matches.saturating_add(1);
                    }
                    results.push(item);
                }
            }
            // REVERSE DATE does not reverse the implicit mailbox sequence tie-break
            // (RFC 5256 §3). Within one mailbox UIDs increase in sequence order.
            results.sort_by_key(|message| (std::cmp::Reverse(message.date), message.uid));
            results.truncate(limit as usize);
        }
        let approximate = !server_date_ordered && candidate_limit < uids.len();
        self.populate_previews(&mut results);
        Ok((
            results,
            total_matches,
            uid_validity,
            approximate,
            candidate_limit as u32,
        ))
    }

    /// Adds real previews to only the summaries already selected for the requested page.
    /// Preview failure is row-local state and never turns a successful mailbox list into an error.
    fn populate_previews(&mut self, summaries: &mut [Summary]) {
        if summaries.is_empty() {
            return;
        }
        let uids: Vec<u32> = summaries.iter().map(|item| item.uid).collect();
        let query = format!("(UID BODY.PEEK[]<0.{PREVIEW_PREFIX_BYTES}>)");
        let fetches = match self.session.uid_fetch(uid_set(&uids), query) {
            Ok(fetches) => fetches,
            Err(_) => {
                for item in summaries {
                    item.preview = MessagePreview::error();
                }
                return;
            }
        };
        for item in summaries {
            item.preview = fetches
                .iter()
                .find(|fetch| fetch.uid == Some(item.uid))
                .and_then(|fetch| fetch.body())
                .map(|raw| preview(raw, &item.subject))
                .unwrap_or_default();
        }
    }

    /// The whole message `uid` of `folder`, without marking it read (`BODY.PEEK[]`).
    pub fn fetch(&mut self, folder: &str, uid: u32) -> Result<Vec<u8>, MailError> {
        self.ensure_selected(folder)?;
        let fetches = self
            .session
            .uid_fetch(uid.to_string(), "BODY.PEEK[]")
            .map_err(imap_err("FETCH"))?;
        fetches
            .iter()
            .find_map(|f| f.body().map(<[u8]>::to_vec))
            .ok_or_else(|| MailError::Imap(format!("message {uid} is gone")))
    }

    /// Strictly read-only fetch of message `uid` in `folder` (`BODY.PEEK[]`), never mutating
    /// `\Seen` or any other flag.
    pub fn peek(&mut self, folder: &str, uid: u32) -> Result<Vec<u8>, MailError> {
        self.read_with_peek(folder, uid, false)
    }

    /// Fetches message `uid` of `folder` via `BODY.PEEK[]`, setting `\Seen` only when `mark_seen`
    /// is true.
    pub fn read_with_peek(
        &mut self,
        folder: &str,
        uid: u32,
        mark_seen: bool,
    ) -> Result<Vec<u8>, MailError> {
        let raw = self.fetch(folder, uid)?;
        if mark_seen {
            self.set_flag(folder, uid, "\\Seen", true)?;
        }
        if let Some(book) = self.contacts.upgrade().filter(|b| b.allowed(folder)) {
            book.learn(
                crate::message::contact_headers(&raw)
                    .into_iter()
                    .map(|m| (m, 0)),
                false,
            );
        }
        Ok(raw)
    }

    /// Sets or clears `flag` (`\Seen`, `\Flagged`) on a UID set.
    pub fn set_flags(
        &mut self,
        folder: &str,
        uids: &[u32],
        flag: &str,
        on: bool,
    ) -> Result<(), MailError> {
        if uids.is_empty() {
            return Ok(());
        }
        self.ensure_selected(folder)?;
        let sign = if on { '+' } else { '-' };
        self.session
            .uid_store(uid_set(uids), format!("{sign}FLAGS.SILENT ({flag})"))
            .map_err(imap_mutation_err("STORE"))?;
        Ok(())
    }

    pub fn set_flag(
        &mut self,
        folder: &str,
        uid: u32,
        flag: &str,
        on: bool,
    ) -> Result<(), MailError> {
        self.set_flags(folder, &[uid], flag, on)
    }

    /// Moves message `uid` to `trash`, or deletes it for good when there is no trash or it is
    /// already there.
    pub fn delete_many(
        &mut self,
        folder: &str,
        uids: &[u32],
        trash: Option<&str>,
    ) -> Result<(), MailError> {
        if uids.is_empty() {
            return Ok(());
        }
        self.ensure_selected(folder)?;
        let caps = self
            .session
            .capabilities()
            .map_err(imap_err("CAPABILITY"))?;
        let uid_set = uid_set(uids);
        let mut copied = false;
        match trash {
            Some(trash) if trash != folder => {
                if caps.has_str("MOVE") {
                    return self
                        .session
                        .uid_mv(&uid_set, trash)
                        .map_err(imap_mutation_err("MOVE"));
                }
                self.session
                    .uid_copy(&uid_set, quoted(trash)?)
                    .map_err(imap_mutation_err("COPY"))?;
                copied = true;
            }
            _ => {}
        }
        let store = self
            .session
            .uid_store(&uid_set, "+FLAGS.SILENT (\\Deleted)")
            .map_err(imap_mutation_err("STORE"));
        if copied {
            store.map_err(|error| {
                partial_mutation_err("COPY completed before STORE failed", error)
            })?;
        } else {
            store?;
        }
        if caps.has_str("UIDPLUS") {
            self.session
                .uid_expunge(&uid_set)
                .map_err(imap_mutation_err("EXPUNGE"))
                .map_err(|error| {
                    partial_mutation_err("STORE completed before EXPUNGE failed", error)
                })?;
        } else {
            self.session
                .expunge()
                .map_err(imap_mutation_err("EXPUNGE"))
                .map_err(|error| {
                    partial_mutation_err("STORE completed before EXPUNGE failed", error)
                })?;
        }
        Ok(())
    }

    pub fn delete(&mut self, folder: &str, uid: u32, trash: Option<&str>) -> Result<(), MailError> {
        self.delete_many(folder, &[uid], trash)
    }

    /// Re-list and re-select before the first STORE. A refused keyword
    /// permits a move-only fallback. A lost response must stop the sequence.
    pub(crate) fn classify(
        &mut self,
        folder: &str,
        epoch: u32,
        uids: &[u32],
        to: &str,
        spam: bool,
        mapping: impl FnOnce() -> Option<Option<String>>,
    ) -> Result<bool, MailError> {
        if epoch == 0
            || uids.is_empty()
            || uids.len() > 1000
            || uids.contains(&0)
            || uids.iter().collect::<std::collections::HashSet<_>>().len() != uids.len()
            || folder == to
        {
            return Err(MailError::MailboxChanged);
        }
        let folders = self.folders()?;
        let junk = if spam { to } else { folder };
        if (!spam && !to.eq_ignore_ascii_case("INBOX"))
            || !folders
                .iter()
                .any(|f| f.name == to || (!spam && f.name.eq_ignore_ascii_case("INBOX")))
        {
            return Err(MailError::MailboxChanged);
        }
        let caps = self
            .session
            .capabilities()
            .map_err(imap_err("CAPABILITY"))?;
        if !caps.has_str("MOVE") && !caps.has_str("UIDPLUS") {
            return Err(MailError::Imap("safe move requires MOVE or UIDPLUS".into()));
        }
        let mailbox = self.session.select(folder).map_err(imap_err("SELECT"))?;
        self.selected = Some((folder.to_owned(), mailbox.uid_validity.unwrap_or(0)));
        if mailbox.uid_validity != Some(epoch) {
            return Err(MailError::MailboxChanged);
        }
        let mapping = mapping().ok_or(MailError::MailboxChanged)?;
        if crate::junk::destination(&folders, mapping.as_deref()).as_deref() != Some(junk) {
            return Err(MailError::MailboxChanged);
        }
        let supports = |keyword: &str| {
            mailbox.permanent_flags.iter().any(|f| {
                matches!(f, Flag::MayCreate)
                    || matches!(f,Flag::Custom(name) if name.eq_ignore_ascii_case(keyword))
            })
        };
        let mut changed = false;
        let mut applied = false;
        let (clear, set) = if spam {
            ("$NotJunk", "$Junk")
        } else {
            ("$Junk", "$NotJunk")
        };
        for (flag, on) in [(clear, false), (set, true)] {
            if !supports(flag) {
                continue;
            }
            match self.set_flags(folder, uids, flag, on) {
                Ok(()) => {
                    changed = true;
                    applied |= flag == "$Junk";
                }
                Err(MailError::Imap(_)) => break,
                Err(e) => return Err(e),
            }
        }
        self.move_with_caps(uids, to, caps.has_str("MOVE"), caps.has_str("UIDPLUS"))
            .map_err(|e| {
                if changed {
                    partial_mutation_err("keyword changed before move failed", e)
                } else {
                    e
                }
            })?;
        Ok(applied)
    }

    /// Moves a UID set to another folder.
    pub fn move_many(&mut self, folder: &str, uids: &[u32], to: &str) -> Result<(), MailError> {
        if uids.is_empty() {
            return Ok(());
        }
        if folder == to {
            return Err(MailError::Imap(
                "the message is already in that folder".into(),
            ));
        }
        self.ensure_selected(folder)?;
        let caps = self
            .session
            .capabilities()
            .map_err(imap_err("CAPABILITY"))?;
        self.move_with_caps(uids, to, caps.has_str("MOVE"), caps.has_str("UIDPLUS"))
    }
    fn move_with_caps(
        &mut self,
        uids: &[u32],
        to: &str,
        can_move: bool,
        uidplus: bool,
    ) -> Result<(), MailError> {
        let uid_set = uid_set(uids);
        if can_move {
            return self
                .session
                .uid_mv(&uid_set, to)
                .map_err(imap_mutation_err("MOVE"));
        }
        self.session
            .uid_copy(&uid_set, quoted(to)?)
            .map_err(imap_mutation_err("COPY"))?;
        self.session
            .uid_store(&uid_set, "+FLAGS.SILENT (\\Deleted)")
            .map_err(imap_mutation_err("STORE"))
            .map_err(|error| partial_mutation_err("COPY completed before STORE failed", error))?;
        if uidplus {
            self.session
                .uid_expunge(&uid_set)
                .map_err(imap_mutation_err("EXPUNGE"))
                .map_err(|error| {
                    partial_mutation_err("COPY/STORE completed before EXPUNGE failed", error)
                })?;
        } else {
            self.session
                .expunge()
                .map_err(imap_mutation_err("EXPUNGE"))
                .map_err(|error| {
                    partial_mutation_err("COPY/STORE completed before EXPUNGE failed", error)
                })?;
        }
        Ok(())
    }

    /// Keeps a copy of `message` in `folder`, marked read (sent mail).
    pub fn append(&mut self, folder: &str, message: &[u8]) -> Result<(), MailError> {
        validate_folder_name(folder)?;
        let escaped = escape_quoted_inner(folder);
        self.session
            .append(&escaped, message)
            .flag(Flag::Seen)
            .finish()
            .map_err(imap_mutation_err("APPEND"))?;
        Ok(())
    }

    /// Appends a draft message to `drafts_folder` with `(\Draft \Seen)` flags.
    ///
    /// When `replace_uid` (`Some((uid_validity, old_uid))`) is provided, verifies `uid_validity`
    /// (when nonzero) before replacing and deletes/expunges the previous draft UID after the new
    /// copy has been saved so re-saving does not create duplicates. Returns `(uid_validity, uid)`
    /// for the drafts folder when reported by the server (`APPENDUID` or `SELECT`).
    pub fn save_draft(
        &mut self,
        drafts_folder: &str,
        raw_rfc822: &[u8],
        replace_uid: Option<(u32, u32)>,
    ) -> Result<(Option<u32>, Option<u32>), MailError> {
        validate_folder_name(drafts_folder)?;
        let mut drafts_uid_validity = None;
        if let Some((expected_validity, _)) = replace_uid {
            if expected_validity != 0 {
                self.require_uid_validity(drafts_folder, expected_validity)?;
                drafts_uid_validity = Some(expected_validity);
            }
        }
        let escaped = escape_quoted_inner(drafts_folder);
        let appended = self
            .session
            .append(&escaped, raw_rfc822)
            .flags([Flag::Draft, Flag::Seen])
            .finish()
            .map_err(imap_mutation_err("APPEND"))?;
        if let Some(v) = appended.uid_validity.filter(|&v| v != 0) {
            drafts_uid_validity = Some(v);
        }
        let new_uid = appended.uids.as_ref().and_then(|uids| {
            uids.first().map(|member| match member {
                UidSetMember::Uid(uid) => *uid,
                UidSetMember::UidRange(range) => *range.start(),
            })
        });
        if let Some((expected_validity, old_uid)) = replace_uid {
            if new_uid != Some(old_uid) {
                let (_, current_validity) = self.select(drafts_folder).map_err(|error| {
                    partial_mutation_err("APPEND completed before SELECT failed", error)
                })?;
                if current_validity != 0 {
                    drafts_uid_validity = Some(current_validity);
                }
                if expected_validity == 0 || current_validity == expected_validity {
                    self.delete_many(drafts_folder, &[old_uid], None)
                        .map_err(|error| {
                            partial_mutation_err(
                                "APPEND completed before draft cleanup failed",
                                error,
                            )
                        })?;
                }
            }
        }
        Ok((drafts_uid_validity, new_uid))
    }

    /// Creates a new mailbox folder.
    pub fn create_folder(&mut self, name: &str) -> Result<(), MailError> {
        validate_folder_name(name)?;
        self.session
            .create(name)
            .map_err(imap_mutation_err("CREATE"))
    }

    /// Renames an existing mailbox folder from `from` to `to`.
    pub fn rename_folder(&mut self, from: &str, to: &str) -> Result<(), MailError> {
        validate_folder_name(from)?;
        validate_folder_name(to)?;
        if from == to {
            return Err(MailError::Imap("folder name is unchanged".into()));
        }
        self.session
            .rename(from, to)
            .map_err(imap_mutation_err("RENAME"))?;
        if self.selected.as_ref().map(|(f, _)| f.as_str()) == Some(from) {
            self.selected = None;
        }
        Ok(())
    }

    /// Deletes a mailbox folder, refusing empty names or `INBOX` (case-insensitively).
    pub fn delete_folder(&mut self, name: &str) -> Result<(), MailError> {
        validate_folder_name(name)?;
        if name.trim().eq_ignore_ascii_case("INBOX") {
            return Err(MailError::Imap("cannot delete INBOX".into()));
        }
        self.session
            .delete(name)
            .map_err(imap_mutation_err("DELETE"))?;
        if self.selected.as_ref().map(|(f, _)| f.as_str()) == Some(name) {
            self.selected = None;
        }
        Ok(())
    }

    /// Permanently removes every message in `folder` (marks `\Deleted` and `EXPUNGE`s), returning
    /// the number of messages removed. Intended for Trash or Spam folders.
    pub fn empty_folder(&mut self, folder: &str) -> Result<u32, MailError> {
        validate_folder_name(folder)?;
        let (exists, _) = self.select(folder)?;
        if exists == 0 {
            return Ok(0);
        }
        self.session
            .store("1:*", "+FLAGS.SILENT (\\Deleted)")
            .map_err(imap_mutation_err("STORE"))?;
        let deleted = self
            .session
            .expunge()
            .map_err(imap_mutation_err("EXPUNGE"))?;
        let expunged = (&deleted).into_iter().count() as u32;
        Ok(if expunged > 0 { expunged } else { exists })
    }

    /// Whether the connection still answers.
    pub fn noop(&mut self) -> Result<(), MailError> {
        self.session.noop().map_err(imap_err("NOOP"))
    }

    pub fn logout(mut self) {
        let _ = self.session.logout();
    }
}

fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn validate_folder_name(name: &str) -> Result<(), MailError> {
    if name.trim().is_empty() {
        return Err(MailError::Imap("folder name is empty".into()));
    }
    if name.contains(['\r', '\n']) {
        return Err(MailError::Imap(format!("bad folder name {name:?}")));
    }
    Ok(())
}

fn escape_quoted_inner(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// `name` as an IMAP quoted string. A name with a line break is refused: it would end the
/// command.
fn quoted(name: &str) -> Result<String, MailError> {
    if name.contains(['\r', '\n']) {
        return Err(MailError::Imap(format!("bad folder name {name:?}")));
    }
    Ok(format!("\"{}\"", escape_quoted_inner(name)))
}

fn non_empty_trimmed(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn format_search_string(value: &str, literal_limit: Option<usize>) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\0') {
                ' '
            } else {
                c
            }
        })
        .collect();
    if !cleaned.is_ascii() {
        if let Some(max_len) = literal_limit {
            if cleaned.len() <= max_len {
                return format!("{{{}+}}\r\n{cleaned}", cleaned.len());
            }
        }
    }
    format!("\"{}\"", escape_quoted_inner(&cleaned))
}

fn flag_only_criteria(filter: &SearchFilter) -> String {
    let mut parts = Vec::new();
    if filter.unread_only {
        parts.push("UNSEEN");
    }
    if filter.starred_only {
        parts.push("FLAGGED");
    }
    if parts.is_empty() {
        "ALL".to_string()
    } else {
        parts.join(" ")
    }
}

fn build_search_criteria(
    filter: &SearchFilter,
    query: Option<&str>,
    from: Option<&str>,
    subject: Option<&str>,
    use_utf8_charset: bool,
    literal_limit: Option<usize>,
    include_text_clause: bool,
) -> (String, bool, bool) {
    let mut parts = Vec::new();
    let mut used_text = false;
    if filter.unread_only {
        parts.push("UNSEEN".to_string());
    }
    if filter.starred_only {
        parts.push("FLAGGED".to_string());
    }
    if let Some(f) = from {
        parts.push(format!("FROM {}", format_search_string(f, literal_limit)));
    }
    if let Some(s) = subject {
        parts.push(format!(
            "SUBJECT {}",
            format_search_string(s, literal_limit)
        ));
    }
    if let Some(q) = query {
        let term = format_search_string(q, literal_limit);
        if include_text_clause {
            used_text = true;
            parts.push(format!(
                "OR (SUBJECT {term}) (OR (FROM {term}) (OR (TO {term}) (TEXT {term})))"
            ));
        } else {
            parts.push(format!(
                "OR (SUBJECT {term}) (OR (FROM {term}) (TO {term}))"
            ));
        }
    }
    if parts.is_empty() {
        return ("ALL".to_string(), false, false);
    }
    if use_utf8_charset {
        (
            format!("CHARSET UTF-8 {}", parts.join(" ")),
            true,
            used_text,
        )
    } else {
        (parts.join(" "), false, used_text)
    }
}

fn summaries_from_fetches(fetches: &imap::types::Fetches) -> Vec<Summary> {
    let mut out: Vec<Summary> = fetches
        .iter()
        .filter_map(|f| {
            let flags: Vec<&str> = f
                .flags()
                .iter()
                .filter_map(|flag| match flag {
                    Flag::Seen => Some("\\Seen"),
                    Flag::Answered => Some("\\Answered"),
                    Flag::Flagged => Some("\\Flagged"),
                    _ => None,
                })
                .collect();
            let mut item = summary_with_date_fallback(
                f.uid?,
                f.header().unwrap_or_default(),
                &flags,
                f.size.unwrap_or(0),
                f.internal_date().map(|date| date.timestamp()).unwrap_or(0),
            );
            if !item.has_attachments && f.bodystructure().is_some_and(bodystructure_has_attachments)
            {
                item.has_attachments = true;
            }
            Some(item)
        })
        .collect();
    out.sort_by_key(|m| std::cmp::Reverse(m.uid));
    out
}

fn bodystructure_has_attachments(bs: &BodyStructure<'_>) -> bool {
    match bs {
        BodyStructure::Basic { common, .. } | BodyStructure::Text { common, .. } => {
            common
                .disposition
                .as_ref()
                .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"))
                || !common.ty.ty.eq_ignore_ascii_case("text")
        }
        BodyStructure::Message { common, body, .. } => {
            common
                .disposition
                .as_ref()
                .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"))
                || bodystructure_has_attachments(body)
        }
        BodyStructure::Multipart { common, bodies, .. } => {
            common.ty.subtype.eq_ignore_ascii_case("mixed")
                || bodies.iter().any(bodystructure_has_attachments)
        }
    }
}

fn contact_folders(folders: &[Folder]) -> std::collections::HashSet<String> {
    let excluded = |role| matches!(role, Some(Role::Junk | Role::Trash | Role::Drafts));
    let roots: Vec<_> = folders
        .iter()
        .filter(|f| excluded(f.role))
        .map(|f| format!("{}/", f.shown))
        .collect();
    folders
        .iter()
        .filter(|f| {
            !excluded(f.role)
                && !f
                    .shown
                    .split('/')
                    .any(|part| excluded(role_by_name(part, part)))
                && !roots.iter().any(|root| f.shown.starts_with(root))
        })
        .map(|f| f.name.clone())
        .collect()
}

fn role_by_name(raw: &str, shown: &str) -> Option<Role> {
    if raw.eq_ignore_ascii_case("INBOX") {
        return Some(Role::Inbox);
    }
    let last = shown.rsplit('/').next().unwrap_or(shown).to_lowercase();
    Some(match last.as_str() {
        "sent"
        | "sent items"
        | "sent messages"
        | "sent mail"
        | "已发送"
        | "送信済み"
        | "送信済みアイテム" => Role::Sent,
        "trash"
        | "deleted items"
        | "deleted messages"
        | "bin"
        | "已删除"
        | "ごみ箱"
        | "削除済みアイテム" => Role::Trash,
        "drafts" | "draft" | "草稿箱" | "草稿" | "下書き" => Role::Drafts,
        "junk" | "spam" | "junk email" | "junk e-mail" | "垃圾邮件" | "迷惑メール" => {
            Role::Junk
        }
        "archive" | "archives" | "归档" | "アーカイブ" => Role::Archive,
        _ => return None,
    })
}

/// A folder name in IMAP's modified UTF-7 (RFC 3501 5.1.3) as text: `&` starts base64 of
/// UTF-16 (`,` for `/`), `-` ends it, `&-` is `&`.
pub fn utf7_decode(name: &str) -> String {
    use base64::engine::general_purpose::STANDARD_NO_PAD;
    use base64::Engine as _;
    let mut out = String::new();
    let mut rest = name;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let end = rest.find('-').unwrap_or(rest.len());
        let chunk = &rest[..end];
        rest = rest.get(end + 1..).unwrap_or("");
        if chunk.is_empty() {
            out.push('&');
            continue;
        }
        match STANDARD_NO_PAD.decode(chunk.replace(',', "/")) {
            Ok(bytes) if bytes.len() % 2 == 0 => {
                let units: Vec<u16> = bytes
                    .chunks(2)
                    .map(|p| u16::from_be_bytes([p[0], p[1]]))
                    .collect();
                out.push_str(&String::from_utf16_lossy(&units));
            }
            _ => {
                out.push('&');
                out.push_str(chunk);
                out.push('-');
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fake_imap as fake_server;

    fn password() -> Credentials {
        Credentials::Password {
            user: "me@example.com".into(),
            password: zeroize::Zeroizing::new("pw".into()),
        }
    }

    const HEADER: &str = "From: Ann <ann@example.com>\r\nSubject: Hi\r\n\
                          Date: Thu, 03 Dec 2026 10:00:00 +0000\r\n\r\n";

    #[test]
    fn mutation_would_block_and_malformed_completion_are_structurally_uncertain() {
        let would_block = imap_mutation_err("STORE")(imap::Error::Io(std::io::Error::from(
            std::io::ErrorKind::WouldBlock,
        )));
        assert!(matches!(would_block, MailError::ImapOutcomeUncertain(_)));

        let malformed = imap_mutation_err("STORE")(imap::Error::Parse(
            imap::error::ParseError::Invalid(b"not a tagged completion".to_vec()),
        ));
        assert!(matches!(malformed, MailError::ImapOutcomeUncertain(_)));
    }

    #[test]
    fn folders_list_read_flag_delete_and_append() {
        let (server, log) = fake_server(|c| {
            let upper = c.to_ascii_uppercase();
            if upper.starts_with("LIST") {
                vec![
                    r#"* LIST (\HasNoChildren) "/" "INBOX""#.into(),
                    r#"* LIST (\HasNoChildren \Trash) "/" "Deleted Items""#.into(),
                    r#"* LIST (\HasNoChildren) "/" "Sent""#.into(),
                    r#"* LIST (\Noselect) "/" "[Gmail]""#.into(),
                    r#"* LIST (\NonExistent) "/" "Old deleted folder""#.into(),
                    r#"* LIST (\HasNoChildren) "/" "Deleted Items/Recovered""#.into(),
                    r#"* LIST (\HasNoChildren) "/" "deleted items/Kept""#.into(),
                    r#"* LIST (\HasNoChildren) "/" "&UXZO1mWHTvZZOQ-""#.into(),
                    r#"* LIST (\HasNoChildren) "." "Work.Projects""#.into(),
                    r#"* LIST (\HasNoChildren) NIL "Flat""#.into(),
                ]
            } else if upper.starts_with("SELECT") {
                vec!["* 3 EXISTS".into(), "* OK [UIDVALIDITY 1] ok".into()]
            } else if upper.starts_with("FETCH") {
                let lit = |seq: u32, uid: u32, flags: &str| {
                    format!(
                        "* {seq} FETCH (UID {uid} FLAGS ({flags}) RFC822.SIZE 100 BODY[HEADER] {{{}}}\r\n{HEADER})",
                        HEADER.len()
                    )
                };
                vec![lit(2, 11, "\\Seen"), lit(3, 12, "")]
            } else if upper.starts_with("UID FETCH") {
                let body = "Subject: Hi\r\n\r\nHello\r\n";
                vec![format!(
                    "* 3 FETCH (UID 12 BODY[] {{{}}}\r\n{body})",
                    body.len()
                )]
            } else if upper.starts_with("CAPABILITY") {
                vec!["* CAPABILITY IMAP4rev1 UIDPLUS".into()]
            } else {
                vec![]
            }
        });
        let mut imap = Imap::connect(&server, &password()).unwrap();
        let folders = imap.folders().unwrap();
        let shown: Vec<_> = folders.iter().map(|f| f.shown.as_str()).collect();
        assert_eq!(
            shown,
            [
                "INBOX",
                "Sent",
                "Deleted Items",
                "deleted items/Kept",
                "Flat",
                "Work/Projects",
                "其他文件夹"
            ]
        );
        assert_eq!(folders[2].role, Some(Role::Trash));
        assert_eq!(folders[1].role, Some(Role::Sent));
        assert_eq!(
            folders
                .iter()
                .find(|f| f.name == "Work.Projects")
                .unwrap()
                .delimiter
                .as_deref(),
            Some(".")
        );
        assert_eq!(
            folders.iter().find(|f| f.name == "Flat").unwrap().delimiter,
            None
        );

        let (list, exists, uid_validity) = imap.list("INBOX", 2).unwrap();
        assert_eq!((exists, uid_validity), (3, 1));
        assert_eq!(list.len(), 2);
        assert_eq!((list[0].uid, list[0].seen), (12, false));
        assert_eq!((list[1].uid, list[1].seen), (11, true));
        assert_eq!(list[0].from, "Ann");

        let raw = imap.fetch("INBOX", 12).unwrap();
        assert!(String::from_utf8(raw).unwrap().contains("Hello"));
        imap.set_flag("INBOX", 12, "\\Seen", true).unwrap();
        // No MOVE: copy to the trash, then delete here.
        imap.delete("INBOX", 12, Some("Deleted Items")).unwrap();
        imap.append("Sent", b"Subject: x\r\n\r\nbody\r\n").unwrap();
        imap.logout();

        let log = log.lock().unwrap().join("\n");
        assert!(log.contains("LOGIN \"me@example.com\" \"pw\""), "{log}");
        assert!(
            log.contains(
                "FETCH 2:3 (UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER])"
            ),
            "{log}"
        );
        assert!(
            log.contains("UID FETCH 12,11 (UID BODY.PEEK[]<0.24576>)"),
            "{log}"
        );
        assert!(log.contains("UID STORE 12 +FLAGS.SILENT (\\Seen)"), "{log}");
        assert!(log.contains("UID COPY 12 \"Deleted Items\""), "{log}");
        assert!(log.contains("UID EXPUNGE 12"), "{log}");
        assert!(log.contains("APPEND \"Sent\" (\\Seen)"), "{log}");
        // SELECT once for INBOX's list, again only after... the same folder is kept.
        assert_eq!(log.matches("SELECT").count(), 1, "{log}");
    }

    #[test]
    fn a_refused_sign_in_is_reported_as_such() {
        let (server, _) = fake_server(|c| {
            if c.starts_with("LOGIN") {
                vec!["!NO [AUTHENTICATIONFAILED] Invalid credentials".into()]
            } else {
                vec![]
            }
        });
        let err = Imap::connect(&server, &password()).err().unwrap();
        assert!(matches!(err, MailError::SignIn(_)), "{err}");
        assert!(err.to_string().contains("Invalid credentials"), "{err}");
    }

    #[test]
    fn oauth_signs_in_with_xoauth2() {
        let (server, log) = fake_server(|c| {
            if c.starts_with("AUTHENTICATE") {
                vec!["+ ".into()]
            } else {
                vec![]
            }
        });
        let token = Credentials::Token {
            user: "me@outlook.com".into(),
            token: zeroize::Zeroizing::new("tok".into()),
        };
        Imap::connect(&server, &token).unwrap().logout();
        let log = log.lock().unwrap().clone();
        use base64::Engine as _;
        let sent = base64::engine::general_purpose::STANDARD
            .encode("user=me@outlook.com\x01auth=Bearer tok\x01\x01");
        assert_eq!(log[..2], ["AUTHENTICATE XOAUTH2".to_string(), sent]);
    }

    #[test]
    fn folder_names_are_decoded_from_modified_utf7() {
        assert_eq!(utf7_decode("&V4NXPpCuTvY-"), "垃圾邮件");
        assert_eq!(utf7_decode("Tom &- Jerry"), "Tom & Jerry");
        assert_eq!(utf7_decode("plain"), "plain");
        assert_eq!(quoted(r#"a "b" \ c"#).unwrap(), r#""a \"b\" \\ c""#);
        assert!(quoted("x\r\nLOGOUT").is_err());
        assert_eq!(role_by_name("Junk", "Junk"), Some(Role::Junk));
        assert_eq!(role_by_name("x", "[Gmail]/Sent Mail"), Some(Role::Sent));
        assert_eq!(role_by_name("x", "[Gmail]/Drafts"), Some(Role::Drafts));
    }

    #[test]
    fn search_supports_flags_from_subject_query_attachments_and_utf8_special_chars() {
        use crate::testing::{stateful_imap, MockImapState};

        let mut initial = MockImapState::default();
        initial.capabilities.push_str(" SORT");
        let inbox = initial.folder_mut("INBOX").unwrap();
        inbox.push(
            &["\\Seen"],
            b"From: Alice <alice@example.com>\r\n\
              To: me@example.com\r\n\
              Subject: Release \"v1\"\r\n\
              Date: Thu, 03 Dec 2026 12:00:00 +0000\r\n\
              Message-ID: <m1@example.com>\r\n\
              Content-Type: text/plain; charset=utf-8\r\n\r\n\
              Body mentions secret-token here.\r\n"
                .to_vec(),
        );
        inbox.push(
            &["\\Flagged"],
            b"From: =?UTF-8?B?5byg5LiJ?= <zhang@example.com>\r\n\
              To: me@example.com\r\n\
              Subject: =?UTF-8?B?5ZKW5ZWh6K6h5YiS?=\r\n\
              Date: Thu, 03 Dec 2026 10:00:00 +0000\r\n\
              Message-ID: <m2@example.com>\r\n\
              In-Reply-To: <m1@example.com>\r\n\
              References: <m1@example.com>\r\n\
              Content-Type: multipart/mixed; boundary=b\r\n\r\n\
              --b\r\nContent-Type: text/plain\r\n\r\nHello\r\n--b--\r\n"
                .to_vec(),
        );
        inbox.push(
            &[],
            b"From: Bob <bob@example.com>\r\n\
              To: me@example.com\r\n\
              Subject: Re: Release \"v1\"\r\n\
              Date: Thu, 03 Dec 2026 11:00:00 +0000\r\n\
              Message-ID: <m3@example.com>\r\n\
              In-Reply-To: <m1@example.com>\r\n\
              References: <m1@example.com>\r\n\
              Content-Type: text/plain; charset=utf-8\r\n\r\n\
              Looks good!\r\n"
                .to_vec(),
        );

        let (server, _, log) = stateful_imap(initial);
        let mut imap = Imap::connect(&server, &password()).unwrap();

        // 1. Unread + Starred + UTF-8 subject ("咖啡计划") + has_attachment.
        let utf8_filter = SearchFilter {
            subject: Some("咖啡".into()),
            unread_only: true,
            starred_only: true,
            has_attachment: true,
            ..SearchFilter::default()
        };
        let (found, total, validity, _, _) = imap.search("INBOX", &utf8_filter, 10).unwrap();
        assert_eq!((total, validity), (1, 1));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].uid, 2);
        assert_eq!(found[0].from, "张三");
        assert_eq!(found[0].subject, "咖啡计划");
        assert_eq!(found[0].message_id.as_deref(), Some("m2@example.com"));
        assert_eq!(found[0].in_reply_to.as_deref(), Some("m1@example.com"));
        assert_eq!(found[0].references, ["m1@example.com"]);
        assert!(found[0].has_attachments);

        // 2. Special quote character in subject + limit capping.
        let quote_filter = SearchFilter {
            subject: Some("Release \"v1\"".into()),
            ..SearchFilter::default()
        };
        let (found, total, _, _, _) = imap.search("INBOX", &quote_filter, 1).unwrap();
        assert_eq!(total, 2);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].uid, 1); // newest by Date, despite its lower UID

        // 3. Body-only text match via `query`.
        let body_filter = SearchFilter {
            query: "secret-token".into(),
            ..SearchFilter::default()
        };
        let (found, total, _, _, _) = imap.search("INBOX", &body_filter, 10).unwrap();
        assert_eq!(total, 1);
        assert_eq!(found[0].uid, 1);

        // 4. `from` filter.
        let from_filter = SearchFilter {
            from: Some("bob@example.com".into()),
            ..SearchFilter::default()
        };
        let (found, total, _, _, _) = imap.search("INBOX", &from_filter, 10).unwrap();
        assert_eq!(total, 1);
        assert_eq!(found[0].uid, 3);

        imap.logout();
        let joined = log.lock().unwrap().join("\n");
        assert!(joined.contains("UID SORT (REVERSE DATE)"), "{joined}");
        assert!(joined.contains("CHARSET UTF-8"), "{joined}");
    }

    #[test]
    fn sort_and_local_ranking_use_internal_date_for_an_undated_recent_message() {
        use crate::testing::{stateful_imap, MockImapState};

        let mut initial = MockImapState::default();
        initial.capabilities.push_str(" SORT");
        let inbox = initial.folder_mut("INBOX").unwrap();
        inbox.push_with_internal_date(
            &[],
            b"Subject: dated newest\r\nDate: Thu, 03 Dec 2026 12:00:00 +0000\r\n\r\nbody\r\n"
                .to_vec(),
            1_700_000_001,
        );
        inbox.push_with_internal_date(
            &[],
            b"Subject: undated recent\r\n\r\nbody\r\n".to_vec(),
            1_796_299_200,
        );
        inbox.push_with_internal_date(
            &[],
            b"Subject: dated older\r\nDate: Thu, 03 Dec 2026 10:00:00 +0000\r\n\r\nbody\r\n"
                .to_vec(),
            1_700_000_003,
        );

        let (server, _, log) = stateful_imap(initial);
        let mut imap = Imap::connect(&server, &password()).unwrap();
        let filter = SearchFilter {
            subject: Some("dated".into()),
            ..SearchFilter::default()
        };
        let (found, total, _, approximate, examined) = imap.search("INBOX", &filter, 2).unwrap();

        assert_eq!(total, 3);
        assert!(!approximate);
        assert_eq!(examined, 2);
        // UID 2's INTERNALDATE is exactly UID 1's Date (2026-12-03 12:00 UTC).
        // The tie keeps mailbox order and the undated message still displaces UID 3.
        assert_eq!(
            found
                .iter()
                .map(|message| (message.uid, message.date))
                .collect::<Vec<_>>(),
            [(1, 1_796_299_200), (2, 1_796_299_200)]
        );
        imap.logout();
        assert!(log.lock().unwrap().iter().any(|command| {
            command.starts_with("UID FETCH") && command.contains("INTERNALDATE")
        }));
    }

    #[test]
    fn search_keeps_server_sort_order_when_fetched_headers_lack_dates() {
        // The server can sort on information not present in a partial FETCH reply.
        let (server, _) = fake_server(|command| {
            let cmd = command.to_ascii_uppercase();
            if cmd.starts_with("SELECT") {
                vec!["* 3 EXISTS".into(), "* OK [UIDVALIDITY 5] ok".into()]
            } else if cmd.starts_with("CAPABILITY") {
                vec!["* CAPABILITY IMAP4rev1 SORT".into()]
            } else if cmd.starts_with("UID SORT") {
                vec!["* SORT 20 10 30".into()]
            } else if cmd.starts_with("UID FETCH") && cmd.contains("HEADER") {
                let header = "Subject: sorted\r\n\r\n";
                [10, 20, 30].into_iter().enumerate().map(|(i, uid)| {
                    format!("* {} FETCH (UID {uid} FLAGS () RFC822.SIZE 100 BODY[HEADER] {{{}}}\r\n{header})", i + 1, header.len())
                }).collect()
            } else {
                vec![]
            }
        });
        let mut imap = Imap::connect(&server, &password()).unwrap();
        let filter = SearchFilter {
            subject: Some("sorted".into()),
            ..Default::default()
        };
        let (found, _, _, _, _) = imap.search("INBOX", &filter, 3).unwrap();
        assert_eq!(
            found.iter().map(|m| m.uid).collect::<Vec<_>>(),
            [20, 10, 30]
        );
        imap.logout();
    }

    #[test]
    fn search_ranks_epoch_invalid_dates_and_ties_consistently() {
        use crate::testing::{stateful_imap, MockImapState};

        for sort in [false, true] {
            let mut initial = MockImapState::default();
            if sort {
                initial.capabilities.push_str(" SORT");
            }
            let inbox = initial.folder_mut("INBOX").unwrap();
            for (date, internal) in [
                ("01 Jan 1970 00:00:00 +0000", 1_900_000_000),
                ("31 Feb 2026 00:00:00 +0000", 90),
                ("01 Jan 1970 00:01:00 +0000", 10),
                ("01 Jan 1970 00:02:00 +0000", 20),
                ("01 Jan 1970 01:02:00 +0100", 30),
            ] {
                inbox.push_with_internal_date(
                    &[],
                    format!("Subject: ranking\r\nDate: {date}\r\n\r\nbody\r\n").into_bytes(),
                    internal,
                );
            }
            let (server, _, _) = stateful_imap(initial);
            let mut imap = Imap::connect(&server, &password()).unwrap();
            let filter = SearchFilter {
                subject: Some("ranking".into()),
                ..Default::default()
            };
            let expected = [(4, 120), (5, 120), (2, 90), (3, 60), (1, 0)];
            for limit in [1, 5] {
                let (found, total, _, approximate, examined) =
                    imap.search("INBOX", &filter, limit).unwrap();
                assert_eq!(total, 5);
                assert!(!approximate);
                assert_eq!(examined, if sort { limit } else { 5 });
                assert_eq!(
                    found.iter().map(|m| (m.uid, m.date)).collect::<Vec<_>>(),
                    &expected[..limit as usize],
                    "SORT={sort}, limit={limit}"
                );
            }
            imap.logout();
        }
    }

    #[test]
    fn search_falls_back_when_server_rejects_charset_utf8() {
        let header_utf8 = "From: =?UTF-8?B?5byg5LiJ?= <zhang@example.com>\r\n\
                           Subject: =?UTF-8?B?5ZKW5ZWh?=\r\n\
                           Date: Thu, 03 Dec 2026 10:00:00 +0000\r\n\r\n";
        let header_other = "From: Bob <bob@example.com>\r\n\
                            Subject: Other\r\n\
                            Date: Thu, 03 Dec 2026 09:00:00 +0000\r\n\r\n";
        let (server, log) = fake_server(move |c| {
            let upper = c.to_ascii_uppercase();
            if upper.starts_with("SELECT") {
                vec!["* 2 EXISTS".into(), "* OK [UIDVALIDITY 5] ok".into()]
            } else if upper.starts_with("CAPABILITY") {
                vec!["* CAPABILITY IMAP4rev1".into()]
            } else if upper.contains("CHARSET UTF-8") {
                vec!["!NO [BADCHARSET] UTF-8 not supported".into()]
            } else if upper.starts_with("UID SEARCH") {
                vec!["* SEARCH 10 11".into()]
            } else if upper.starts_with("UID FETCH") {
                vec![
                    format!(
                        "* 1 FETCH (UID 10 FLAGS () RFC822.SIZE 100 BODY[HEADER] {{{}}}\r\n{header_other})",
                        header_other.len()
                    ),
                    format!(
                        "* 2 FETCH (UID 11 FLAGS () RFC822.SIZE 100 BODY[HEADER] {{{}}}\r\n{header_utf8})",
                        header_utf8.len()
                    ),
                ]
            } else {
                vec![]
            }
        });
        let mut imap = Imap::connect(&server, &password()).unwrap();
        let filter = SearchFilter {
            subject: Some("咖啡".into()),
            unread_only: true,
            ..SearchFilter::default()
        };
        let (found, total, validity, _, _) = imap.search("INBOX", &filter, 10).unwrap();
        assert_eq!((total, validity), (1, 5));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].uid, 11);
        assert_eq!(found[0].subject, "咖啡");
        imap.logout();
        let log = log.lock().unwrap().join("\n");
        assert!(log.contains("UID SEARCH CHARSET UTF-8"), "{log}");
        assert!(log.contains("UID SEARCH UNSEEN"), "{log}");
    }

    #[test]
    fn draft_save_and_replace_avoids_duplicates_and_handles_missing_appenduid() {
        use crate::compose::Draft;
        use crate::testing::{stateful_imap, MockImapState};

        let (server, state, log) = stateful_imap(MockImapState::default());
        let mut imap = Imap::connect(&server, &password()).unwrap();

        let folders = imap.folders().unwrap();
        let drafts = folders
            .iter()
            .find(|f| f.role == Some(Role::Drafts))
            .unwrap();
        assert_eq!(drafts.name, "Drafts");

        // Save an incomplete draft (no recipient, empty subject).
        let first_raw = Draft {
            body: "first version".into(),
            ..Draft::default()
        }
        .build_draft("Me", "me@example.com")
        .unwrap();
        let (val1, uid1) = imap.save_draft("Drafts", &first_raw, None).unwrap();
        assert_eq!((val1, uid1), (Some(2), Some(1)));
        {
            let st = state.lock().unwrap();
            let folder = st.folder("Drafts").unwrap();
            assert_eq!(folder.messages.len(), 1);
            assert!(folder.messages[0].flags.iter().any(|f| f == "\\Draft"));
            assert!(folder.messages[0].flags.iter().any(|f| f == "\\Seen"));
        }

        // Replace draft uid1 with uid2: old draft is expunged, leaving no duplicates.
        let second_raw = Draft {
            to: "ann@example.com".into(),
            subject: "Updated draft".into(),
            body: "second version".into(),
            ..Draft::default()
        }
        .build_draft("Me", "me@example.com")
        .unwrap();
        let (val2, uid2) = imap
            .save_draft("Drafts", &second_raw, Some((2, 1)))
            .unwrap();
        assert_eq!((val2, uid2), (Some(2), Some(2)));
        {
            let st = state.lock().unwrap();
            let folder = st.folder("Drafts").unwrap();
            assert_eq!(folder.messages.len(), 1);
            assert_eq!(folder.messages[0].uid, 2);
            let parsed = crate::message::parse(&folder.messages[0].raw);
            assert_eq!(parsed.subject, "Updated draft");
            assert_eq!(parsed.text.trim(), "second version");
        }

        // Server omitting APPENDUID returns Ok((Some(2), None)).
        state.lock().unwrap().return_appenduid = false;
        let (val3, uid3) = imap
            .save_draft("Drafts", &second_raw, Some((2, 2)))
            .unwrap();
        assert_eq!((val3, uid3), (Some(2), None));
        assert_eq!(
            state
                .lock()
                .unwrap()
                .folder("Drafts")
                .unwrap()
                .messages
                .len(),
            1
        );

        imap.logout();
        let log = log.lock().unwrap().join("\n");
        assert!(log.contains("APPEND \"Drafts\" (\\Draft \\Seen)"), "{log}");
    }

    #[test]
    fn folder_create_rename_delete_refuse_inbox_and_empty_trash() {
        use crate::testing::{stateful_imap, MockImapState};

        let mut initial = MockImapState::default();
        let trash = initial.folder_mut("Trash").unwrap();
        trash.push(&["\\Seen"], b"Subject: old 1\r\n\r\nbye 1\r\n".to_vec());
        trash.push(&[], b"Subject: old 2\r\n\r\nbye 2\r\n".to_vec());
        trash.push(&["\\Seen"], b"Subject: old 3\r\n\r\nbye 3\r\n".to_vec());

        let (server, state, _) = stateful_imap(initial);
        let mut imap = Imap::connect(&server, &password()).unwrap();

        // Create -> Rename -> Delete.
        imap.create_folder("Projects").unwrap();
        assert!(imap.folders().unwrap().iter().any(|f| f.name == "Projects"));

        imap.rename_folder("Projects", "Work").unwrap();
        let names: Vec<_> = imap
            .folders()
            .unwrap()
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert!(names.contains(&"Work".to_string()));
        assert!(!names.contains(&"Projects".to_string()));

        // Refuse empty name or INBOX (case-insensitively).
        assert!(imap.delete_folder("").is_err());
        assert!(imap.delete_folder("   ").is_err());
        assert!(imap.delete_folder("INBOX").is_err());
        assert!(imap.delete_folder("inbox").is_err());
        assert!(imap.delete_folder("InBoX").is_err());
        assert!(state.lock().unwrap().folder("INBOX").is_some());

        imap.delete_folder("Work").unwrap();
        assert!(state.lock().unwrap().folder("Work").is_none());

        // Empty Trash.
        let removed = imap.empty_folder("Trash").unwrap();
        assert_eq!(removed, 3);
        assert!(state
            .lock()
            .unwrap()
            .folder("Trash")
            .unwrap()
            .messages
            .is_empty());
        assert_eq!(imap.empty_folder("Trash").unwrap(), 0);

        imap.logout();
    }

    #[test]
    fn list_and_search_request_bodystructure_and_detect_nested_attachments() {
        let signed_header = "From: Alice <alice@example.com>\r\n\
                             Subject: Signed PDF\r\n\
                             Date: Thu, 03 Dec 2026 10:00:00 +0000\r\n\
                             Content-Type: multipart/signed; boundary=sig\r\n\r\n";
        let bs = r#"((("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "7BIT" 12 1)("APPLICATION" "PDF" ("NAME" "doc.pdf") NIL NIL "BASE64" 64 NIL ("ATTACHMENT" ("FILENAME" "doc.pdf"))) "MIXED")("APPLICATION" "PGP-SIGNATURE" NIL NIL NIL "7BIT" 32) "SIGNED")"#;
        let (server, log) = fake_server(move |c| {
            let upper = c.to_ascii_uppercase();
            if upper.starts_with("SELECT") {
                vec!["* 1 EXISTS".into(), "* OK [UIDVALIDITY 7] ok".into()]
            } else if upper.starts_with("UID SEARCH") {
                vec!["* SEARCH 42".into()]
            } else if upper.starts_with("FETCH") || upper.starts_with("UID FETCH") {
                vec![format!(
                    "* 1 FETCH (UID 42 FLAGS () RFC822.SIZE 512 BODYSTRUCTURE {bs} BODY[HEADER] {{{}}}\r\n{signed_header})",
                    signed_header.len()
                )]
            } else {
                vec![]
            }
        });
        let mut imap = Imap::connect(&server, &password()).unwrap();

        let (listed, _, _) = imap.list("INBOX", 10).unwrap();
        assert_eq!(listed.len(), 1);
        assert!(
            listed[0].has_attachments,
            "nested attachment inside multipart/signed must be detected via BODYSTRUCTURE"
        );

        let filter = SearchFilter {
            has_attachment: true,
            ..SearchFilter::default()
        };
        let (found, total, _, _, _) = imap.search("INBOX", &filter, 10).unwrap();
        assert_eq!(total, 1);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].uid, 42);
        assert!(found[0].has_attachments);

        imap.logout();
        let joined = log.lock().unwrap().join("\n");
        assert!(
            joined.contains("(UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER])"),
            "{joined}"
        );
    }

    #[test]
    fn list_and_search_fetch_real_bounded_previews_without_setting_seen() {
        use crate::message::PreviewState;
        use crate::testing::{stateful_imap, MockImapState};

        let mut initial = MockImapState::default();
        let inbox = initial.folder_mut("INBOX").unwrap();
        inbox.push(
            &[],
            b"From: Plain <plain@example.com>\r\nSubject: Plain subject\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nPlain preview body\r\n".to_vec(),
        );
        inbox.push(
            &[],
            b"From: Html <html@example.com>\r\nSubject: HTML subject\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>HTML-only <b>preview</b></p>\r\n".to_vec(),
        );
        inbox.push(
            &[],
            b"From: Mime <mime@example.com>\r\nSubject: MIME subject\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\nRW5jb2RlZCBNSU1FIHByZXZpZXc=\r\n--x--\r\n".to_vec(),
        );
        let (server, state, log) = stateful_imap(initial);
        let mut imap = Imap::connect(&server, &password()).unwrap();

        let (listed, _, _) = imap.list("INBOX", 3).unwrap();
        assert_eq!(
            listed[0].preview.text.as_deref(),
            Some("Encoded MIME preview")
        );
        assert_eq!(listed[1].preview.text.as_deref(), Some("HTML-only preview"));
        assert_eq!(
            listed[2].preview.text.as_deref(),
            Some("Plain preview body")
        );
        assert!(listed
            .iter()
            .all(|item| item.preview.state == PreviewState::Available));

        let filter = SearchFilter {
            subject: Some("HTML subject".into()),
            ..SearchFilter::default()
        };
        let (found, total, _, _, _) = imap.search("INBOX", &filter, 1).unwrap();
        assert_eq!(total, 1);
        assert_eq!(found[0].preview.text.as_deref(), Some("HTML-only preview"));
        assert!(state
            .lock()
            .unwrap()
            .folder("INBOX")
            .unwrap()
            .messages
            .iter()
            .all(|message| !message.flags.iter().any(|flag| flag == "\\Seen")));

        imap.logout();
        let joined = log.lock().unwrap().join("\n");
        assert!(joined.contains("BODY.PEEK[]<0.24576>"), "{joined}");
        assert!(!joined.contains(" STORE "), "{joined}");
    }

    #[test]
    fn broad_search_without_sort_has_a_bounded_fetch_budget() {
        use crate::testing::{stateful_imap, MockImapState};

        let mut initial = MockImapState::default();
        let inbox = initial.folder_mut("INBOX").unwrap();
        for index in 0..2_000 {
            inbox.push(
                &[],
                format!(
                    "Subject: match {index}\r\nDate: Thu, 03 Dec 2026 10:{:02}:00 +0000\r\n\r\nbody\r\n",
                    index % 60
                )
                .into_bytes(),
            );
        }
        let (server, _, log) = stateful_imap(initial);
        let mut imap = Imap::connect(&server, &password()).unwrap();
        let filter = SearchFilter {
            subject: Some("match".into()),
            ..SearchFilter::default()
        };
        let (found, total, _, approximate, _) = imap.search("INBOX", &filter, 10).unwrap();
        assert_eq!(total, 2_000);
        assert_eq!(found.len(), 10);
        assert!(approximate);
        imap.logout();

        let log = log.lock().unwrap();
        let header_fetches = log
            .iter()
            .filter(|command| command.starts_with("UID FETCH") && command.contains("HEADER"))
            .count();
        assert!(header_fetches <= SEARCH_MAX_BATCHES, "{log:?}");
        assert!(
            header_fetches < 20,
            "search must not scan the whole mailbox"
        );
    }

    #[test]
    fn local_filter_search_reports_when_the_candidate_scan_is_truncated() {
        use crate::testing::{stateful_imap, MockImapState};

        let mut initial = MockImapState::default();
        let inbox = initial.folder_mut("INBOX").unwrap();
        for index in 0..501 {
            inbox.push(
                &[],
                format!("Subject: message {index}\r\n\r\nplain body\r\n").into_bytes(),
            );
        }
        let (server, _, _) = stateful_imap(initial);
        let mut imap = Imap::connect(&server, &password()).unwrap();
        let filter = SearchFilter {
            has_attachment: true,
            ..SearchFilter::default()
        };
        let (found, total, _, truncated, examined) = imap.search("INBOX", &filter, 10).unwrap();
        assert!(found.is_empty());
        assert_eq!(total, 0);
        assert!(truncated);
        assert_eq!(examined, 100);
        imap.logout();
    }

    #[test]
    fn preview_fetch_failure_keeps_the_list_and_marks_preview_error() {
        use crate::message::PreviewState;

        let header = "From: Ann <ann@example.com>\r\nSubject: Still listed\r\n\r\n";
        let (server, _) = fake_server(move |command| {
            let upper = command.to_ascii_uppercase();
            if upper.starts_with("SELECT") {
                vec!["* 1 EXISTS".into(), "* OK [UIDVALIDITY 3] ok".into()]
            } else if upper.starts_with("FETCH") {
                vec![format!(
                    "* 1 FETCH (UID 9 FLAGS () RFC822.SIZE 999 BODY[HEADER] {{{}}}\r\n{header})",
                    header.len()
                )]
            } else if upper.starts_with("UID FETCH") && upper.contains("<0.24576>") {
                vec!["!NO partial fetch unavailable".into()]
            } else {
                vec![]
            }
        });
        let mut imap = Imap::connect(&server, &password()).unwrap();
        let (listed, total, validity) = imap.list("INBOX", 1).unwrap();
        assert_eq!((listed.len(), total, validity), (1, 1, 3));
        assert_eq!(listed[0].preview.state, PreviewState::Error);
        imap.logout();
    }

    #[test]
    fn peek_fetches_body_without_setting_seen_flag() {
        use crate::testing::{stateful_imap, MockImapState};

        let mut initial = MockImapState::default();
        initial.folder_mut("INBOX").unwrap().push(
            &[],
            b"From: Ann <ann@example.com>\r\nSubject: Unread\r\n\r\nSecret body\r\n".to_vec(),
        );
        let (server, state, log) = stateful_imap(initial);
        let mut imap = Imap::connect(&server, &password()).unwrap();

        let raw = imap.peek("INBOX", 1).unwrap();
        assert!(String::from_utf8(raw).unwrap().contains("Secret body"));
        assert!(
            state.lock().unwrap().folder("INBOX").unwrap().messages[0]
                .flags
                .is_empty(),
            "peek must NOT set \\Seen"
        );
        let joined = log.lock().unwrap().join("\n");
        assert!(joined.contains("BODY.PEEK[]"), "{joined}");
        assert!(!joined.contains("STORE"), "{joined}");

        imap.logout();
    }
}

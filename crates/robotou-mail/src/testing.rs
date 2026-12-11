//! Scripted IMAP and SMTP servers on loopback, for tests here and in the mail tab's.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use crate::message;
use crate::net::{Security, Server};

/// A scripted IMAP server on loopback: each command line it is sent is passed to `answer`, which gives
/// the untagged lines; then the tagged OK (or the NO/BAD `answer` put first, as `!NO ...`).
pub fn fake_imap(
    answer: impl Fn(&str) -> Vec<String> + Send + Sync + 'static,
) -> (Server, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let answer = Arc::new(answer);
    let log_all = log.clone();
    // Every connection is served the same way (each mail pane has its own).
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(s) = s else { return };
            let seen = log_all.clone();
            let answer = answer.clone();
            std::thread::spawn(move || serve_imap(s, &*answer, &seen));
        }
    });
    (Server::new("127.0.0.1", port, Security::Plain), log)
}

fn read_imap_command(
    r: &mut BufReader<std::net::TcpStream>,
    w: &mut std::net::TcpStream,
) -> Option<(String, String, Option<Vec<u8>>)> {
    let mut line = String::new();
    if r.read_line(&mut line).unwrap_or(0) == 0 {
        return None;
    }
    let line = line.trim_end_matches(['\r', '\n']).to_string();
    let (tag, first_cmd) = line.split_once(' ').unwrap_or((&line, ""));
    let tag = tag.to_string();
    let mut command = first_cmd.to_string();
    let mut append_body = None;

    loop {
        if let Some(n) = command
            .strip_suffix("+}")
            .and_then(|c| c.rsplit_once('{'))
            .and_then(|(_, n)| n.parse::<usize>().ok())
        {
            // Non-synchronizing literal ({n+}): client sends bytes immediately without waiting
            // for `+ `. Replace the `{n+}` marker with a quoted string for easy command parsing.
            let mut lit = vec![0; n];
            r.read_exact(&mut lit).ok()?;
            let text = String::from_utf8_lossy(&lit);
            let escaped = format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
            let cut = command.rfind('{').unwrap_or(command.len());
            command.truncate(cut);
            command.push_str(&escaped);
            let mut rest = String::new();
            if r.read_line(&mut rest).unwrap_or(0) == 0 {
                break;
            }
            command.push_str(rest.trim_end_matches(['\r', '\n']));
            continue;
        }
        if let Some(n) = command
            .strip_suffix('}')
            .and_then(|c| c.rsplit_once('{'))
            .and_then(|(_, n)| n.parse::<usize>().ok())
        {
            // Synchronizing literal ({n}), e.g. APPEND body.
            w.write_all(b"+ go ahead\r\n").ok()?;
            let mut body = vec![0; n];
            r.read_exact(&mut body).ok()?;
            let mut rest = String::new();
            let _ = r.read_line(&mut rest);
            append_body = Some(body);
        }
        break;
    }
    Some((tag, command, append_body))
}

fn serve_imap(
    s: std::net::TcpStream,
    answer: &(impl Fn(&str) -> Vec<String> + ?Sized),
    seen: &Mutex<Vec<String>>,
) {
    {
        let mut w = s.try_clone().unwrap();
        let mut r = BufReader::new(s);
        w.write_all(b"* OK fake IMAP ready\r\n").unwrap();
        while let Some((tag, command, _append_body)) = read_imap_command(&mut r, &mut w) {
            seen.lock().unwrap().push(command.clone());
            let mut status = "OK done".to_string();
            for out in answer(&command) {
                if out.starts_with('+') {
                    // A continuation: the client's next line is logged as an answer.
                    w.write_all(format!("{out}\r\n").as_bytes()).unwrap();
                    let mut more = String::new();
                    r.read_line(&mut more).unwrap();
                    seen.lock().unwrap().push(more.trim_end().to_string());
                } else if let Some(s) = out.strip_prefix('!') {
                    status = s.to_string();
                } else {
                    w.write_all(out.as_bytes()).unwrap();
                    w.write_all(b"\r\n").unwrap();
                }
            }
            w.write_all(format!("{tag} {status}\r\n").as_bytes())
                .unwrap();
            if command.starts_with("LOGOUT") {
                return;
            }
        }
    }
}

/// One stored message inside [`MockFolder`].
#[derive(Debug, Clone)]
pub struct MockMessage {
    pub uid: u32,
    pub flags: Vec<String>,
    pub raw: Vec<u8>,
    pub internal_date: i64,
}

/// One mailbox inside [`MockImapState`].
#[derive(Debug, Clone)]
pub struct MockFolder {
    pub name: String,
    pub attributes: Vec<String>,
    pub uid_validity: u32,
    pub next_uid: u32,
    pub messages: Vec<MockMessage>,
}

impl MockFolder {
    pub fn new(name: impl Into<String>, attributes: &[&str], uid_validity: u32) -> Self {
        Self {
            name: name.into(),
            attributes: attributes.iter().map(|s| (*s).to_string()).collect(),
            uid_validity,
            next_uid: 1,
            messages: Vec::new(),
        }
    }

    pub fn push(&mut self, flags: &[&str], raw: impl Into<Vec<u8>>) -> u32 {
        self.push_with_internal_date(flags, raw, 1_700_000_000 + i64::from(self.next_uid))
    }

    pub fn push_with_internal_date(
        &mut self,
        flags: &[&str],
        raw: impl Into<Vec<u8>>,
        internal_date: i64,
    ) -> u32 {
        let uid = self.next_uid;
        self.next_uid += 1;
        self.messages.push(MockMessage {
            uid,
            flags: flags.iter().map(|s| (*s).to_string()).collect(),
            raw: raw.into(),
            internal_date,
        });
        uid
    }
}

/// Mutable state backing [`stateful_imap`].
#[derive(Debug, Clone)]
pub struct MockImapState {
    pub folders: Vec<MockFolder>,
    pub return_appenduid: bool,
    pub capabilities: String,
}

impl Default for MockImapState {
    fn default() -> Self {
        Self {
            folders: vec![
                MockFolder::new("INBOX", &["\\HasNoChildren"], 1),
                MockFolder::new("Drafts", &["\\HasNoChildren", "\\Drafts"], 2),
                MockFolder::new("Sent", &["\\HasNoChildren", "\\Sent"], 3),
                MockFolder::new("Trash", &["\\HasNoChildren", "\\Trash"], 4),
            ],
            return_appenduid: true,
            capabilities: "IMAP4rev1 UIDPLUS MOVE LITERAL+".to_string(),
        }
    }
}

impl MockImapState {
    pub fn folder(&self, name: &str) -> Option<&MockFolder> {
        self.folders.iter().find(|f| f.name == name)
    }

    pub fn folder_mut(&mut self, name: &str) -> Option<&mut MockFolder> {
        self.folders.iter_mut().find(|f| f.name == name)
    }
}

/// Return tuple of [`stateful_imap`]: server address, live mailbox state, and command log.
pub type StatefulImapHandle = (Server, Arc<Mutex<MockImapState>>, Arc<Mutex<Vec<String>>>);

/// A stateful in-memory IMAP server on loopback supporting `LIST`, `SELECT`, `FETCH`,
/// `UID FETCH`, `UID SEARCH`, `APPEND` (with optional `APPENDUID`), `STORE`/`UID STORE`,
/// `EXPUNGE`/`UID EXPUNGE`, `UID COPY`, `UID MOVE`, `CREATE`, `RENAME`, and `DELETE`.
pub fn stateful_imap(initial: MockImapState) -> StatefulImapHandle {
    stateful_imap_losing_responses(initial, &[])
}

/// A [`stateful_imap`] server that applies a matching command, then closes the connection before
/// sending its response. Each prefix is consumed once across all connections.
pub fn stateful_imap_losing_responses(
    initial: MockImapState,
    command_prefixes: &[&str],
) -> StatefulImapHandle {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Mutex::new(initial));
    let log = Arc::new(Mutex::new(Vec::new()));
    let lost = Arc::new(Mutex::new(
        command_prefixes
            .iter()
            .map(|prefix| prefix.to_ascii_uppercase())
            .collect::<Vec<_>>(),
    ));
    let state_all = state.clone();
    let log_all = log.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(s) = s else { return };
            let state = state_all.clone();
            let log = log_all.clone();
            let lost = lost.clone();
            std::thread::spawn(move || serve_stateful_imap(s, &state, &log, &lost));
        }
    });
    (Server::new("127.0.0.1", port, Security::Plain), state, log)
}

fn serve_stateful_imap(
    s: std::net::TcpStream,
    state: &Mutex<MockImapState>,
    seen: &Mutex<Vec<String>>,
    lost_responses: &Mutex<Vec<String>>,
) {
    let mut w = s.try_clone().unwrap();
    let mut r = BufReader::new(s);
    let _ = w.write_all(b"* OK mock IMAP ready\r\n");
    let mut selected: Option<String> = None;

    while let Some((tag, command, append_body)) = read_imap_command(&mut r, &mut w) {
        seen.lock().unwrap().push(command.clone());
        let mut st = state.lock().unwrap();
        let (untagged, status, quit) =
            dispatch_stateful(&mut st, &mut selected, &command, append_body);
        drop(st);
        let upper = command.to_ascii_uppercase();
        let lose_response = {
            let mut prefixes = lost_responses.lock().unwrap();
            prefixes
                .iter()
                .position(|prefix| upper.starts_with(prefix.as_str()))
                .map(|at| prefixes.remove(at))
                .is_some()
        };
        if lose_response {
            return;
        }
        for line in untagged {
            if w.write_all(&line).is_err() || w.write_all(b"\r\n").is_err() {
                return;
            }
        }
        if w.write_all(format!("{tag} {status}\r\n").as_bytes())
            .is_err()
        {
            return;
        }
        if quit {
            return;
        }
    }
}

fn dispatch_stateful(
    state: &mut MockImapState,
    selected: &mut Option<String>,
    command: &str,
    append_body: Option<Vec<u8>>,
) -> (Vec<Vec<u8>>, String, bool) {
    let upper = command.to_ascii_uppercase();
    if upper.starts_with("LOGOUT") {
        return (vec![b"* BYE bye".to_vec()], "OK logged out".into(), true);
    }
    if upper.starts_with("LOGIN") || upper.starts_with("NOOP") || upper.starts_with("CLOSE") {
        if upper.starts_with("CLOSE") {
            *selected = None;
        }
        return (vec![], "OK done".into(), false);
    }
    if upper.starts_with("CAPABILITY") {
        return (
            vec![format!("* CAPABILITY {}", state.capabilities).into_bytes()],
            "OK done".into(),
            false,
        );
    }
    if upper.starts_with("LIST ") {
        let lines = state
            .folders
            .iter()
            .map(|f| {
                format!(
                    "* LIST ({}) \"/\" \"{}\"",
                    f.attributes.join(" "),
                    escape_imap(&f.name)
                )
                .into_bytes()
            })
            .collect();
        return (lines, "OK LIST completed".into(), false);
    }
    if upper.starts_with("SELECT ") || upper.starts_with("EXAMINE ") {
        let rest = command.split_once(' ').map(|(_, r)| r).unwrap_or("");
        let (name, _) = parse_imap_atom_or_quoted(rest.trim());
        let Some(folder) = state.folder(&name) else {
            return (vec![], format!("NO no such mailbox {name}"), false);
        };
        *selected = Some(folder.name.clone());
        let lines = vec![
            format!("* {} EXISTS", folder.messages.len()).into_bytes(),
            format!("* OK [UIDVALIDITY {}] ok", folder.uid_validity).into_bytes(),
        ];
        return (lines, "OK [READ-WRITE] SELECT completed".into(), false);
    }
    if upper.starts_with("CREATE ") {
        let rest = command[7..].trim();
        let (name, _) = parse_imap_atom_or_quoted(rest);
        if name.is_empty() || state.folder(&name).is_some() {
            return (vec![], format!("NO cannot create {name}"), false);
        }
        let next_validity = state
            .folders
            .iter()
            .map(|f| f.uid_validity)
            .max()
            .unwrap_or(0)
            + 1;
        state
            .folders
            .push(MockFolder::new(name, &["\\HasNoChildren"], next_validity));
        return (vec![], "OK CREATE completed".into(), false);
    }
    if upper.starts_with("RENAME ") {
        let rest = command[7..].trim();
        let (from, after_from) = parse_imap_atom_or_quoted(rest);
        let (to, _) = parse_imap_atom_or_quoted(after_from.trim());
        if state.folder(&from).is_none() || state.folder(&to).is_some() || to.is_empty() {
            return (vec![], "NO cannot rename".into(), false);
        }
        if let Some(f) = state.folder_mut(&from) {
            f.name = to.clone();
        }
        if selected.as_deref() == Some(from.as_str()) {
            *selected = Some(to);
        }
        return (vec![], "OK RENAME completed".into(), false);
    }
    if upper.starts_with("DELETE ") {
        let rest = command[7..].trim();
        let (name, _) = parse_imap_atom_or_quoted(rest);
        if name.eq_ignore_ascii_case("INBOX") {
            return (vec![], "NO cannot delete INBOX".into(), false);
        }
        let before = state.folders.len();
        state.folders.retain(|f| f.name != name);
        if state.folders.len() == before {
            return (vec![], format!("NO no such mailbox {name}"), false);
        }
        if selected.as_deref() == Some(name.as_str()) {
            *selected = None;
        }
        return (vec![], "OK DELETE completed".into(), false);
    }
    if upper.starts_with("APPEND ") {
        let rest = command[7..].trim();
        let (folder_name, after_folder) = parse_imap_atom_or_quoted(rest);
        let after_folder = after_folder.trim();
        let flags: Vec<String> = if let Some(inner) = after_folder.strip_prefix('(') {
            inner
                .split_once(')')
                .map(|(f, _)| f.split_whitespace().map(str::to_string).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let Some(folder) = state.folder_mut(&folder_name) else {
            return (vec![], format!("NO no such mailbox {folder_name}"), false);
        };
        let uid = folder.next_uid;
        folder.next_uid += 1;
        let validity = folder.uid_validity;
        folder.messages.push(MockMessage {
            uid,
            flags,
            raw: append_body.unwrap_or_default(),
            internal_date: 1_700_000_000 + i64::from(uid),
        });
        let status = if state.return_appenduid {
            format!("OK [APPENDUID {validity} {uid}] APPEND completed")
        } else {
            "OK APPEND completed".into()
        };
        return (vec![], status, false);
    }
    if upper.starts_with("UID SORT ") {
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        let Some(folder) = state.folder(sel) else {
            return (vec![], "NO no such mailbox".into(), false);
        };
        let Some((sort, rest)) = command[9..].trim().split_once(") ") else {
            return (vec![], "BAD malformed SORT".into(), false);
        };
        let criteria = rest
            .split_once(' ')
            .map(|(_, value)| value)
            .unwrap_or("ALL");
        let tokens = tokenize_search(criteria);
        let mut pos = 0;
        let mut exprs = Vec::new();
        while pos < tokens.len() {
            match parse_search_key(&tokens, &mut pos) {
                Ok(expr) => exprs.push(expr),
                Err(msg) => return (vec![], format!("BAD {msg}"), false),
            }
        }
        let mut matched: Vec<(i64, u32)> = folder
            .messages
            .iter()
            .filter(|m| exprs.iter().all(|e| eval_search_key(e, m)))
            .map(|m| {
                let header = split_header(&m.raw);
                let sent_date = message::summary(m.uid, header, &[], m.raw.len() as u32).date;
                (
                    if sent_date == 0 {
                        m.internal_date
                    } else {
                        sent_date
                    },
                    m.uid,
                )
            })
            .collect();
        matched.sort_by_key(|&(date, uid)| (date, uid));
        if sort.to_ascii_uppercase().contains("REVERSE DATE") {
            matched.reverse();
        }
        let ids: Vec<String> = matched
            .into_iter()
            .map(|(_, uid)| uid.to_string())
            .collect();
        let line = if ids.is_empty() {
            b"* SORT".to_vec()
        } else {
            format!("* SORT {}", ids.join(" ")).into_bytes()
        };
        return (vec![line], "OK SORT completed".into(), false);
    }
    if upper.starts_with("UID SEARCH ") {
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        let Some(folder) = state.folder(sel) else {
            return (vec![], "NO no such mailbox".into(), false);
        };
        let criteria = command[11..].trim();
        let tokens = tokenize_search(criteria);
        let mut pos = 0;
        if tokens
            .get(pos)
            .is_some_and(|t| t.eq_ignore_ascii_case("CHARSET"))
        {
            pos += 2; // skip CHARSET <name>
        }
        let mut exprs = Vec::new();
        while pos < tokens.len() {
            match parse_search_key(&tokens, &mut pos) {
                Ok(expr) => exprs.push(expr),
                Err(msg) => return (vec![], format!("BAD {msg}"), false),
            }
        }
        let matched: Vec<String> = folder
            .messages
            .iter()
            .filter(|m| exprs.iter().all(|e| eval_search_key(e, m)))
            .map(|m| m.uid.to_string())
            .collect();
        let line = if matched.is_empty() {
            b"* SEARCH".to_vec()
        } else {
            format!("* SEARCH {}", matched.join(" ")).into_bytes()
        };
        return (vec![line], "OK SEARCH completed".into(), false);
    }
    if upper.starts_with("UID FETCH ") || upper.starts_with("FETCH ") {
        let by_uid = upper.starts_with("UID FETCH ");
        let rest = if by_uid {
            &command[10..]
        } else {
            &command[6..]
        };
        let (set_str, items) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        let Some(folder) = state.folder(sel) else {
            return (vec![], "NO no such mailbox".into(), false);
        };
        let max_id = if by_uid {
            folder.messages.iter().map(|m| m.uid).max().unwrap_or(0)
        } else {
            folder.messages.len() as u32
        };
        let items_upper = items.to_ascii_uppercase();
        let want_header = items_upper.contains("HEADER");
        let want_internal_date = items_upper.contains("INTERNALDATE");
        let want_body = items_upper.contains("BODY.PEEK[]") || items_upper.contains("BODY[]");
        let partial = items_upper
            .split_once("BODY.PEEK[]<0.")
            .or_else(|| items_upper.split_once("BODY[]<0."))
            .and_then(|(_, rest)| rest.split_once('>'))
            .and_then(|(count, _)| count.parse::<usize>().ok());
        let mut lines = Vec::new();
        for (idx, msg) in folder.messages.iter().enumerate() {
            let seq = (idx + 1) as u32;
            let key = if by_uid { msg.uid } else { seq };
            if !in_id_set(key, set_str, max_id) {
                continue;
            }
            let mut resp = format!(
                "* {seq} FETCH (UID {} FLAGS ({}) RFC822.SIZE {}",
                msg.uid,
                msg.flags.join(" "),
                msg.raw.len()
            )
            .into_bytes();
            if want_internal_date {
                use chrono::{DateTime, Utc};
                if let Some(date) = DateTime::<Utc>::from_timestamp(msg.internal_date, 0) {
                    resp.extend_from_slice(
                        format!(" INTERNALDATE \"{}\"", date.format("%d-%b-%Y %H:%M:%S %z"))
                            .as_bytes(),
                    );
                }
            }
            if want_header {
                let header = split_header(&msg.raw);
                resp.extend_from_slice(
                    format!(" BODY[HEADER] {{{}}}\r\n", header.len()).as_bytes(),
                );
                resp.extend_from_slice(header);
            } else if want_body {
                let count = partial.unwrap_or(msg.raw.len()).min(msg.raw.len());
                if partial.is_some() {
                    resp.extend_from_slice(format!(" BODY[]<0> {{{count}}}\r\n").as_bytes());
                } else {
                    resp.extend_from_slice(format!(" BODY[] {{{count}}}\r\n").as_bytes());
                }
                resp.extend_from_slice(&msg.raw[..count]);
            }
            resp.push(b')');
            lines.push(resp);
        }
        return (lines, "OK FETCH completed".into(), false);
    }
    if upper.starts_with("UID STORE ") || upper.starts_with("STORE ") {
        let by_uid = upper.starts_with("UID STORE ");
        let rest = if by_uid {
            &command[10..]
        } else {
            &command[6..]
        };
        let (set_str, action) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        let Some(folder) = state.folder_mut(sel) else {
            return (vec![], "NO no such mailbox".into(), false);
        };
        let max_id = if by_uid {
            folder.messages.iter().map(|m| m.uid).max().unwrap_or(0)
        } else {
            folder.messages.len() as u32
        };
        let action_trim = action.trim();
        let mode = if action_trim.starts_with('+') {
            '+'
        } else if action_trim.starts_with('-') {
            '-'
        } else {
            '='
        };
        let flags: Vec<String> = action_trim
            .split_once('(')
            .and_then(|(_, r)| r.rsplit_once(')'))
            .map(|(inner, _)| inner.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        for (idx, msg) in folder.messages.iter_mut().enumerate() {
            let key = if by_uid { msg.uid } else { (idx + 1) as u32 };
            if !in_id_set(key, set_str, max_id) {
                continue;
            }
            match mode {
                '+' => {
                    for f in &flags {
                        if !msg.flags.iter().any(|x| x.eq_ignore_ascii_case(f)) {
                            msg.flags.push(f.clone());
                        }
                    }
                }
                '-' => {
                    msg.flags
                        .retain(|x| !flags.iter().any(|f| x.eq_ignore_ascii_case(f)));
                }
                _ => {
                    msg.flags = flags.clone();
                }
            }
        }
        return (vec![], "OK STORE completed".into(), false);
    }
    if upper.starts_with("UID EXPUNGE ") || upper == "EXPUNGE" {
        let uid_filter = upper
            .starts_with("UID EXPUNGE ")
            .then(|| command[12..].trim().to_string());
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        let Some(folder) = state.folder_mut(sel) else {
            return (vec![], "NO no such mailbox".into(), false);
        };
        let max_uid = folder.messages.iter().map(|m| m.uid).max().unwrap_or(0);
        let mut lines = Vec::new();
        let mut kept = Vec::new();
        let mut seq = 1u32;
        for msg in folder.messages.drain(..) {
            let deleted = msg
                .flags
                .iter()
                .any(|f| f.eq_ignore_ascii_case("\\Deleted"));
            let in_scope = uid_filter
                .as_deref()
                .is_none_or(|set| in_id_set(msg.uid, set, max_uid));
            if deleted && in_scope {
                lines.push(format!("* {seq} EXPUNGE").into_bytes());
            } else {
                kept.push(msg);
                seq += 1;
            }
        }
        folder.messages = kept;
        return (lines, "OK EXPUNGE completed".into(), false);
    }
    if upper.starts_with("UID COPY ") || upper.starts_with("UID MOVE ") {
        let is_move = upper.starts_with("UID MOVE ");
        let rest = command[9..].trim();
        let (set_str, target_raw) = rest.split_once(' ').unwrap_or((rest, ""));
        let (target_name, _) = parse_imap_atom_or_quoted(target_raw.trim());
        let Some(sel) = selected.as_deref() else {
            return (vec![], "NO no mailbox selected".into(), false);
        };
        if state.folder(&target_name).is_none() {
            return (vec![], format!("NO no such mailbox {target_name}"), false);
        }
        let copied: Vec<MockMessage> = {
            let Some(src) = state.folder_mut(sel) else {
                return (vec![], "NO no such mailbox".into(), false);
            };
            let max_uid = src.messages.iter().map(|m| m.uid).max().unwrap_or(0);
            let mut out = Vec::new();
            let mut remaining = Vec::new();
            for msg in src.messages.drain(..) {
                if in_id_set(msg.uid, set_str, max_uid) {
                    out.push(msg.clone());
                    if !is_move {
                        remaining.push(msg);
                    }
                } else {
                    remaining.push(msg);
                }
            }
            src.messages = remaining;
            out
        };
        if let Some(dst) = state.folder_mut(&target_name) {
            for mut m in copied {
                m.uid = dst.next_uid;
                dst.next_uid += 1;
                dst.messages.push(m);
            }
        }
        return (vec![], "OK done".into(), false);
    }

    (vec![], "OK done".into(), false)
}

fn escape_imap(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn parse_imap_atom_or_quoted(input: &str) -> (String, &str) {
    let input = input.trim_start();
    if let Some(rest) = input.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => {
                    if let Some((_, next)) = chars.next() {
                        out.push(next);
                    }
                }
                '"' => return (out, &rest[i + 1..]),
                _ => out.push(c),
            }
        }
        (out, "")
    } else {
        match input.find(char::is_whitespace) {
            Some(i) => (input[..i].to_string(), &input[i..]),
            None => (input.to_string(), ""),
        }
    }
}

fn split_header(raw: &[u8]) -> &[u8] {
    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        &raw[..pos + 4]
    } else if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
        &raw[..pos + 2]
    } else {
        raw
    }
}

fn in_id_set(id: u32, set: &str, max_id: u32) -> bool {
    for part in set.split(',') {
        let part = part.trim();
        if let Some((start, end)) = part.split_once(':') {
            let lo = parse_seq_num(start, max_id);
            let hi = parse_seq_num(end, max_id);
            let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
            if id >= lo && id <= hi {
                return true;
            }
        } else if parse_seq_num(part, max_id) == id {
            return true;
        }
    }
    false
}

fn parse_seq_num(s: &str, max_id: u32) -> u32 {
    if s == "*" {
        max_id
    } else {
        s.parse::<u32>().unwrap_or(0)
    }
}

enum SearchExpr {
    All,
    Flag(String, bool),
    From(String),
    To(String),
    Subject(String),
    Text(String),
    Body(String),
    Or(Box<SearchExpr>, Box<SearchExpr>),
    Not(Box<SearchExpr>),
    And(Vec<SearchExpr>),
}

fn tokenize_search(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut rest = input.trim();
    while !rest.is_empty() {
        if rest.starts_with('(') {
            tokens.push("(".into());
            rest = rest[1..].trim_start();
        } else if rest.starts_with(')') {
            tokens.push(")".into());
            rest = rest[1..].trim_start();
        } else if rest.starts_with('"') {
            let (val, after) = parse_imap_atom_or_quoted(rest);
            tokens.push(val);
            rest = after.trim_start();
        } else {
            let end = rest
                .find(|c: char| c.is_whitespace() || c == '(' || c == ')')
                .unwrap_or(rest.len());
            tokens.push(rest[..end].to_string());
            rest = rest[end..].trim_start();
        }
    }
    tokens
}

fn parse_search_key(tokens: &[String], pos: &mut usize) -> Result<SearchExpr, String> {
    let tok = tokens
        .get(*pos)
        .ok_or_else(|| "unexpected end of search criteria".to_string())?;
    *pos += 1;
    if tok == "(" {
        let mut inner = Vec::new();
        while tokens.get(*pos).map(String::as_str) != Some(")") {
            if *pos >= tokens.len() {
                return Err("unclosed '('".into());
            }
            inner.push(parse_search_key(tokens, pos)?);
        }
        *pos += 1; // consume ')'
        return Ok(SearchExpr::And(inner));
    }
    match tok.to_ascii_uppercase().as_str() {
        "ALL" => Ok(SearchExpr::All),
        "UNSEEN" => Ok(SearchExpr::Flag("\\Seen".into(), false)),
        "SEEN" => Ok(SearchExpr::Flag("\\Seen".into(), true)),
        "FLAGGED" => Ok(SearchExpr::Flag("\\Flagged".into(), true)),
        "UNFLAGGED" => Ok(SearchExpr::Flag("\\Flagged".into(), false)),
        "DELETED" => Ok(SearchExpr::Flag("\\Deleted".into(), true)),
        "DRAFT" => Ok(SearchExpr::Flag("\\Draft".into(), true)),
        "FROM" => Ok(SearchExpr::From(next_search_arg(tokens, pos)?)),
        "TO" => Ok(SearchExpr::To(next_search_arg(tokens, pos)?)),
        "SUBJECT" => Ok(SearchExpr::Subject(next_search_arg(tokens, pos)?)),
        "TEXT" => Ok(SearchExpr::Text(next_search_arg(tokens, pos)?)),
        "BODY" => Ok(SearchExpr::Body(next_search_arg(tokens, pos)?)),
        "OR" => {
            let a = parse_search_key(tokens, pos)?;
            let b = parse_search_key(tokens, pos)?;
            Ok(SearchExpr::Or(Box::new(a), Box::new(b)))
        }
        "NOT" => Ok(SearchExpr::Not(Box::new(parse_search_key(tokens, pos)?))),
        other => Err(format!("unsupported search key {other}")),
    }
}

fn next_search_arg(tokens: &[String], pos: &mut usize) -> Result<String, String> {
    let arg = tokens
        .get(*pos)
        .ok_or_else(|| "missing search argument".to_string())?
        .clone();
    *pos += 1;
    Ok(arg)
}

fn eval_search_key(expr: &SearchExpr, msg: &MockMessage) -> bool {
    let parsed = message::parse(&msg.raw);
    let raw_lower = String::from_utf8_lossy(&msg.raw).to_lowercase();
    match expr {
        SearchExpr::All => true,
        SearchExpr::Flag(flag, want) => {
            msg.flags.iter().any(|f| f.eq_ignore_ascii_case(flag)) == *want
        }
        SearchExpr::From(q) => {
            let q = q.to_lowercase();
            parsed
                .from
                .iter()
                .any(|m| m.shown().to_lowercase().contains(&q))
        }
        SearchExpr::To(q) => {
            let q = q.to_lowercase();
            parsed
                .to
                .iter()
                .any(|m| m.shown().to_lowercase().contains(&q))
        }
        SearchExpr::Subject(q) => parsed.subject.to_lowercase().contains(&q.to_lowercase()),
        SearchExpr::Body(q) => parsed.text.to_lowercase().contains(&q.to_lowercase()),
        SearchExpr::Text(q) => {
            let q = q.to_lowercase();
            parsed.subject.to_lowercase().contains(&q)
                || parsed.text.to_lowercase().contains(&q)
                || parsed
                    .from
                    .iter()
                    .any(|m| m.shown().to_lowercase().contains(&q))
                || parsed
                    .to
                    .iter()
                    .any(|m| m.shown().to_lowercase().contains(&q))
                || raw_lower.contains(&q)
        }
        SearchExpr::Or(a, b) => eval_search_key(a, msg) || eval_search_key(b, msg),
        SearchExpr::Not(a) => !eval_search_key(a, msg),
        SearchExpr::And(list) => list.iter().all(|e| eval_search_key(e, msg)),
    }
}

/// A scripted SMTP server on loopback offering `auth` (e.g. `PLAIN LOGIN`); logs what it is sent.
pub fn fake_smtp(auth: &'static str, accept: bool) -> (Server, Arc<Mutex<Vec<String>>>) {
    fake_smtp_with_data_ack(auth, accept, true)
}

/// A [`fake_smtp`] server that can accept DATA and close before acknowledging the message.
pub fn fake_smtp_with_data_ack(
    auth: &'static str,
    accept: bool,
    acknowledge_data: bool,
) -> (Server, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    std::thread::spawn(move || {
        for accepted_stream in listener.incoming() {
            let Ok(s) = accepted_stream else { return };
            serve_fake_smtp_connection(s, &seen, auth, accept, acknowledge_data);
        }
    });
    (Server::new("127.0.0.1", port, Security::Plain), log)
}

fn serve_fake_smtp_connection(
    s: std::net::TcpStream,
    seen: &Mutex<Vec<String>>,
    auth: &str,
    accept: bool,
    acknowledge_data: bool,
) {
    let mut w = s.try_clone().unwrap();
    let mut r = BufReader::new(s);
    let mut say = |text: &str| w.write_all(format!("{text}\r\n").as_bytes()).unwrap();
    say("220 fake ESMTP");
    let mut in_data = false;
    let mut login_step = 0;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end_matches(['\r', '\n']).to_string();
        seen.lock().unwrap().push(line.clone());
        if in_data {
            if line == "." {
                if !acknowledge_data {
                    return;
                }
                in_data = false;
                say("250 queued");
            }
            continue;
        }
        if login_step > 0 {
            login_step += 1;
            say(if login_step == 2 {
                "334 UGFzc3dvcmQ6"
            } else {
                "235 ok"
            });
            if login_step == 3 {
                login_step = 0;
            }
            continue;
        }
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("EHLO") {
            say("250-fake");
            say("250-SIZE 1000000");
            say(&format!("250 AUTH {auth}"));
        } else if upper.starts_with("AUTH LOGIN") {
            login_step = 1;
            say("334 VXNlcm5hbWU6");
        } else if upper.starts_with("AUTH") {
            say(if accept {
                "235 ok"
            } else {
                "535 5.7.8 bad credentials"
            });
        } else if upper.starts_with("DATA") {
            in_data = true;
            say("354 go");
        } else if upper.starts_with("QUIT") {
            say("221 bye");
            return;
        } else {
            say("250 ok");
        }
    }
}

/// A token endpoint on loopback that answers every request with `body` (JSON); its URL.
pub fn fake_token_server(body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/token", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { return };
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap_or(0);
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut sent = vec![0; length];
            let _ = reader.read_exact(&mut sent);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

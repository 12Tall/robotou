//! Reading mail over IMAP: folders, the newest messages of a folder, a whole message, flags,
//! deleting (to the trash) and keeping sent mail.

use std::cell::Cell;
use std::io::{Read, Write};
use std::net::TcpStream;

use imap::types::Flag;
use imap_proto::NameAttribute;

use crate::message::{summary, Summary};
use crate::net::{self, Security, Server, Stream};
use crate::{Credentials, MailError};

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
    session: imap::Session<Stream>,
    selected: Option<String>,
}

fn imap_err(what: &str) -> impl FnOnce(imap::Error) -> MailError + '_ {
    move |e| MailError::Imap(format!("{what}: {e}"))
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
        let client = match server.security {
            Security::Tls => {
                let mut c = imap::Client::new(net::tls(tcp, &server.host).map_err(io)?);
                c.read_greeting().map_err(imap_err("greeting"))?;
                c
            }
            Security::Plain => {
                let mut c = imap::Client::new(Stream::Plain(tcp));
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
                imap::Client::new(net::tls(tcp, &server.host).map_err(io)?)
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
            selected: None,
        })
    }

    /// Every folder that can hold mail: the inbox first, then by role, then by name.
    pub fn folders(&mut self) -> Result<Vec<Folder>, MailError> {
        let names = self
            .session
            .list(Some(""), Some("*"))
            .map_err(imap_err("LIST"))?;
        let mut out: Vec<Folder> = names
            .iter()
            .filter(|n| !n.attributes().contains(&NameAttribute::NoSelect))
            .map(|n| {
                let delimiter = n.delimiter().unwrap_or("/");
                let decoded = utf7_decode(n.name());
                let shown = if delimiter == "/" {
                    decoded
                } else {
                    decoded.replace(delimiter, "/")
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
                }
            })
            .collect();
        // One folder per role: a marked one over one named like it.
        let mut seen = Vec::new();
        for f in &mut out {
            if let Some(role) = f.role {
                if seen.contains(&role) {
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

    fn select(&mut self, folder: &str) -> Result<u32, MailError> {
        let mailbox = self.session.select(folder).map_err(imap_err("SELECT"))?;
        self.selected = Some(folder.to_string());
        Ok(mailbox.exists)
    }

    fn ensure_selected(&mut self, folder: &str) -> Result<(), MailError> {
        if self.selected.as_deref() != Some(folder) {
            self.select(folder)?;
        }
        Ok(())
    }

    /// The newest `count` messages of `folder`, newest first, and how many it holds.
    pub fn list(&mut self, folder: &str, count: u32) -> Result<(Vec<Summary>, u32), MailError> {
        let exists = self.select(folder)?;
        if exists == 0 || count == 0 {
            return Ok((Vec::new(), exists));
        }
        let first = exists.saturating_sub(count - 1).max(1);
        let fetches = self
            .session
            .fetch(
                format!("{first}:{exists}"),
                "(UID FLAGS RFC822.SIZE BODY.PEEK[HEADER])",
            )
            .map_err(imap_err("FETCH"))?;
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
                Some(summary(
                    f.uid?,
                    f.header().unwrap_or_default(),
                    &flags,
                    f.size.unwrap_or(0),
                ))
            })
            .collect();
        out.sort_by_key(|m| std::cmp::Reverse(m.uid));
        Ok((out, exists))
    }

    /// The whole message `uid` of `folder`, without marking it read.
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

    /// Sets or clears `flag` (`\Seen`, `\Flagged`) on message `uid`.
    pub fn set_flag(
        &mut self,
        folder: &str,
        uid: u32,
        flag: &str,
        on: bool,
    ) -> Result<(), MailError> {
        self.ensure_selected(folder)?;
        let sign = if on { '+' } else { '-' };
        self.session
            .uid_store(uid.to_string(), format!("{sign}FLAGS.SILENT ({flag})"))
            .map_err(imap_err("STORE"))?;
        Ok(())
    }

    /// Moves message `uid` to `trash`, or deletes it for good when there is no trash or it is
    /// already there.
    pub fn delete(&mut self, folder: &str, uid: u32, trash: Option<&str>) -> Result<(), MailError> {
        self.ensure_selected(folder)?;
        let caps = self
            .session
            .capabilities()
            .map_err(imap_err("CAPABILITY"))?;
        let uid_set = uid.to_string();
        match trash {
            Some(trash) if trash != folder => {
                if caps.has_str("MOVE") {
                    return self
                        .session
                        .uid_mv(&uid_set, trash)
                        .map_err(imap_err("MOVE"));
                }
                // The imap crate sends COPY's folder as given: quote it here.
                self.session
                    .uid_copy(&uid_set, quoted(trash)?)
                    .map_err(imap_err("COPY"))?;
            }
            _ => {}
        }
        self.session
            .uid_store(&uid_set, "+FLAGS.SILENT (\\Deleted)")
            .map_err(imap_err("STORE"))?;
        if caps.has_str("UIDPLUS") {
            self.session
                .uid_expunge(&uid_set)
                .map_err(imap_err("EXPUNGE"))?;
        } else {
            self.session.expunge().map_err(imap_err("EXPUNGE"))?;
        }
        Ok(())
    }

    /// Keeps a copy of `message` in `folder`, marked read (sent mail).
    pub fn append(&mut self, folder: &str, message: &[u8]) -> Result<(), MailError> {
        self.session
            .append(folder, message)
            .flag(Flag::Seen)
            .finish()
            .map_err(imap_err("APPEND"))?;
        Ok(())
    }

    /// Whether the connection still answers.
    pub fn noop(&mut self) -> Result<(), MailError> {
        self.session.noop().map_err(imap_err("NOOP"))
    }

    pub fn logout(mut self) {
        let _ = self.session.logout();
    }
}

/// `name` as an IMAP quoted string. A name with a line break is refused: it would end the
/// command.
fn quoted(name: &str) -> Result<String, MailError> {
    if name.contains(['\r', '\n']) {
        return Err(MailError::Imap(format!("bad folder name {name:?}")));
    }
    Ok(format!(
        "\"{}\"",
        name.replace('\\', "\\\\").replace('"', "\\\"")
    ))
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
pub(crate) mod tests {
    use super::*;
    use crate::net::Security;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A scripted IMAP server: each command line it is sent is passed to `answer`, which gives
    /// the untagged lines; then the tagged OK (or the NO/BAD `answer` put first, as `!NO ...`).
    pub fn fake_server(
        answer: impl Fn(&str) -> Vec<String> + Send + 'static,
    ) -> (Server, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut w = s.try_clone().unwrap();
            let mut r = BufReader::new(s);
            w.write_all(b"* OK fake IMAP ready\r\n").unwrap();
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let line = line.trim_end().to_string();
                let (tag, command) = line.split_once(' ').unwrap_or((&line, ""));
                let (tag, command) = (tag.to_string(), command.to_string());
                // APPEND sends a literal: take it.
                if let Some(n) = command
                    .strip_suffix('}')
                    .and_then(|c| c.rsplit_once('{'))
                    .and_then(|(_, n)| n.parse::<usize>().ok())
                {
                    w.write_all(b"+ go ahead\r\n").unwrap();
                    let mut body = vec![0; n + 2];
                    r.read_exact(&mut body).unwrap();
                }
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
        });
        (Server::new("127.0.0.1", port, Security::Plain), log)
    }

    fn password() -> Credentials {
        Credentials::Password {
            user: "me@example.com".into(),
            password: zeroize::Zeroizing::new("pw".into()),
        }
    }

    const HEADER: &str = "From: Ann <ann@example.com>\r\nSubject: Hi\r\n\
                          Date: Thu, 03 Dec 2026 10:00:00 +0000\r\n\r\n";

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
                    r#"* LIST (\HasNoChildren) "/" "&UXZO1mWHTvZZOQ-""#.into(),
                    r#"* LIST (\HasNoChildren) "." "Work.Projects""#.into(),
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
                "Work/Projects",
                "其他文件夹"
            ]
        );
        assert_eq!(folders[2].role, Some(Role::Trash));
        assert_eq!(folders[1].role, Some(Role::Sent));

        let (list, exists) = imap.list("INBOX", 2).unwrap();
        assert_eq!(exists, 3);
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
            log.contains("FETCH 2:3 (UID FLAGS RFC822.SIZE BODY.PEEK[HEADER])"),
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
    }
}

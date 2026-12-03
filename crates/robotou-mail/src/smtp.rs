//! Sending mail over SMTP (RFC 5321): EHLO, STARTTLS when asked, AUTH (PLAIN, LOGIN or
//! XOAUTH2), then one message to its recipients.

use std::io::{BufRead, BufReader, Read, Write};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

use crate::net::{self, Security, Server, Stream};
use crate::{Credentials, MailError};

/// One SMTP connection.
struct Conn {
    reader: BufReader<Stream>,
}

/// A reply: its code and its text (lines joined).
struct Reply {
    code: u16,
    text: String,
}

impl Conn {
    fn stream(&mut self) -> &mut Stream {
        self.reader.get_mut()
    }

    fn read(&mut self) -> Result<Reply, MailError> {
        let mut text = Vec::new();
        loop {
            let mut line = String::new();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|e| MailError::Smtp(format!("reading: {e}")))?;
            if n == 0 {
                return Err(MailError::Smtp("the server closed the connection".into()));
            }
            let line = line.trim_end();
            let code = line
                .get(..3)
                .and_then(|c| c.parse::<u16>().ok())
                .ok_or_else(|| MailError::Smtp(format!("not an SMTP reply: {line}")))?;
            text.push(line.get(4..).unwrap_or("").to_string());
            // `250-` continues; `250 ` ends.
            if line.as_bytes().get(3) != Some(&b'-') {
                return Ok(Reply {
                    code,
                    text: text.join("\n"),
                });
            }
        }
    }

    fn send(&mut self, line: &str) -> Result<Reply, MailError> {
        let stream = self.stream();
        stream
            .write_all(line.as_bytes())
            .and_then(|_| stream.write_all(b"\r\n"))
            .and_then(|_| stream.flush())
            .map_err(|e| MailError::Smtp(format!("writing: {e}")))?;
        self.read()
    }

    /// Sends `line` and checks the reply's code is `want`; `what` names the step in errors
    /// (never the line, which may hold a secret).
    fn expect(&mut self, line: &str, want: u16, what: &str) -> Result<Reply, MailError> {
        let reply = self.send(line)?;
        if reply.code != want {
            return Err(MailError::Smtp(format!(
                "{what}: {} {}",
                reply.code, reply.text
            )));
        }
        Ok(reply)
    }
}

fn greeting(conn: &mut Conn) -> Result<(), MailError> {
    let hello = conn.read()?;
    if hello.code != 220 {
        return Err(MailError::Smtp(format!(
            "greeting: {} {}",
            hello.code, hello.text
        )));
    }
    Ok(())
}

/// EHLO, and what the server offers (upper case).
fn ehlo(conn: &mut Conn) -> Result<Vec<String>, MailError> {
    let reply = conn.expect("EHLO localhost", 250, "EHLO")?;
    Ok(reply
        .text
        .lines()
        .skip(1)
        .map(|l| l.trim().to_ascii_uppercase())
        .collect())
}

fn connect(server: &Server) -> Result<(Conn, Vec<String>), MailError> {
    let io = |e: std::io::Error| MailError::Io(format!("{server}: {e}"));
    let tcp = net::tcp(server).map_err(io)?;
    let first = match server.security {
        Security::Tls => net::tls(tcp, &server.host).map_err(io)?,
        Security::StartTls | Security::Plain => Stream::Plain(tcp),
    };
    let mut conn = Conn {
        reader: BufReader::new(first),
    };
    greeting(&mut conn)?;
    let mut offers = ehlo(&mut conn)?;
    if server.security == Security::StartTls {
        if !offers.iter().any(|o| o == "STARTTLS") {
            return Err(MailError::Smtp(format!(
                "{}: the server does not offer STARTTLS",
                server.host
            )));
        }
        conn.expect("STARTTLS", 220, "STARTTLS")?;
        // Nothing may be buffered past the 220: TLS starts on the raw socket.
        if !conn.reader.buffer().is_empty() {
            return Err(MailError::Smtp("data after STARTTLS's answer".into()));
        }
        let Stream::Plain(tcp) = conn.reader.into_inner() else {
            unreachable!("STARTTLS starts plain")
        };
        conn = Conn {
            reader: BufReader::new(net::tls(tcp, &server.host).map_err(io)?),
        };
        offers = ehlo(&mut conn)?;
    }
    Ok((conn, offers))
}

fn authenticate(
    conn: &mut Conn,
    offers: &[String],
    credentials: &Credentials,
    host: &str,
) -> Result<(), MailError> {
    let mechanisms: Vec<String> = offers
        .iter()
        .filter_map(|o| {
            o.strip_prefix("AUTH")
                .map(|m| m.trim_start_matches(['=', ' ']))
        })
        .flat_map(|m| m.split_whitespace().map(str::to_string).collect::<Vec<_>>())
        .collect();
    let has = |m: &str| mechanisms.iter().any(|x| x == m);
    let refused = |r: Reply| MailError::SignIn(format!("SMTP {host}: {} {}", r.code, r.text));
    match credentials {
        Credentials::Token { user, token } => {
            let initial = STANDARD.encode(crate::oauth::xoauth2(user, token).as_bytes());
            let mut reply = conn.send(&format!("AUTH XOAUTH2 {initial}"))?;
            if reply.code == 334 {
                // The server's error, as a challenge: an empty line ends it.
                reply = conn.send("")?;
            }
            if reply.code != 235 {
                return Err(refused(reply));
            }
        }
        Credentials::Password { user, password } => {
            let reply = if has("PLAIN") || !has("LOGIN") {
                let plain = zeroize::Zeroizing::new(format!("\0{user}\0{}", password.as_str()));
                conn.send(&format!("AUTH PLAIN {}", STANDARD.encode(plain.as_bytes())))?
            } else {
                conn.expect("AUTH LOGIN", 334, "AUTH LOGIN")?;
                conn.expect(&STANDARD.encode(user), 334, "AUTH LOGIN")?;
                conn.send(&STANDARD.encode(password.as_bytes()))?
            };
            if reply.code != 235 {
                return Err(refused(reply));
            }
        }
    }
    Ok(())
}

/// The message as DATA sends it: CRLF line ends, lines starting with `.` doubled, and the
/// closing `.` line.
fn data_bytes(message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(message.len() + 64);
    let mut line_start = true;
    let mut prev = 0u8;
    for &b in message {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        if line_start && b == b'.' {
            out.push(b'.');
        }
        out.push(b);
        line_start = b == b'\n';
        prev = b;
    }
    if !out.ends_with(b"\r\n") {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b".\r\n");
    out
}

/// Sends `message` from `from` to `recipients` through `server`.
pub fn send(
    server: &Server,
    credentials: &Credentials,
    from: &str,
    recipients: &[String],
    message: &[u8],
) -> Result<(), MailError> {
    let (mut conn, offers) = connect(server)?;
    authenticate(&mut conn, &offers, credentials, &server.host)?;
    conn.expect(&format!("MAIL FROM:<{from}>"), 250, "MAIL FROM")?;
    for to in recipients {
        let reply = conn.send(&format!("RCPT TO:<{to}>"))?;
        if !matches!(reply.code, 250 | 251) {
            return Err(MailError::Smtp(format!(
                "{to}: {} {}",
                reply.code, reply.text
            )));
        }
    }
    conn.expect("DATA", 354, "DATA")?;
    conn.stream()
        .write_all(&data_bytes(message))
        .and_then(|_| conn.stream().flush())
        .map_err(|e| MailError::Smtp(format!("writing: {e}")))?;
    let done = conn.read()?;
    if done.code != 250 {
        return Err(MailError::Smtp(format!(
            "the message was refused: {} {}",
            done.code, done.text
        )));
    }
    let _ = conn.send("QUIT");
    // Drain the close so the server sees a clean end.
    let _ = conn.reader.read(&mut [0u8; 64]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A scripted SMTP server offering `auth` (e.g. `PLAIN LOGIN`); logs what it is sent.
    fn fake_server(auth: &'static str, accept: bool) -> (Server, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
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
        });
        (Server::new("127.0.0.1", port, Security::Plain), log)
    }

    fn password() -> Credentials {
        Credentials::Password {
            user: "me@example.com".into(),
            password: zeroize::Zeroizing::new("pw".into()),
        }
    }

    #[test]
    fn a_message_is_sent_with_auth_plain_and_dot_stuffing() {
        let (server, log) = fake_server("PLAIN LOGIN", true);
        let to = vec!["a@example.com".to_string(), "b@example.com".to_string()];
        send(
            &server,
            &password(),
            "me@example.com",
            &to,
            b"Subject: x\n\n.hidden\nend",
        )
        .unwrap();
        let log = log.lock().unwrap().clone();
        let plain = STANDARD.encode("\0me@example.com\0pw");
        assert!(log.contains(&format!("AUTH PLAIN {plain}")), "{log:?}");
        assert!(log.contains(&"MAIL FROM:<me@example.com>".to_string()));
        assert!(log.contains(&"RCPT TO:<b@example.com>".to_string()));
        assert!(log.contains(&"..hidden".to_string()), "{log:?}");
        assert_eq!(log.last().map(String::as_str), Some("QUIT"));
    }

    #[test]
    fn login_is_used_when_plain_is_not_offered_and_refusals_are_sign_in_errors() {
        let (server, log) = fake_server("LOGIN", true);
        send(
            &server,
            &password(),
            "me@example.com",
            &["a@example.com".into()],
            b"x",
        )
        .unwrap();
        let log = log.lock().unwrap().clone();
        assert!(log.contains(&STANDARD.encode("me@example.com")), "{log:?}");
        assert!(log.contains(&STANDARD.encode("pw")));

        let (server, _) = fake_server("PLAIN XOAUTH2", false);
        let token = Credentials::Token {
            user: "me@outlook.com".into(),
            token: zeroize::Zeroizing::new("tok".into()),
        };
        let err = send(
            &server,
            &token,
            "me@outlook.com",
            &["a@example.com".into()],
            b"x",
        )
        .unwrap_err();
        assert!(matches!(err, MailError::SignIn(_)), "{err}");
        assert!(err.to_string().contains("bad credentials"));
    }

    #[test]
    fn data_ends_lines_with_crlf_and_doubles_leading_dots() {
        assert_eq!(data_bytes(b"a\n.b\r\nc"), b"a\r\n..b\r\nc\r\n.\r\n");
        assert_eq!(data_bytes(b".\r\n"), b"..\r\n.\r\n");
    }
}

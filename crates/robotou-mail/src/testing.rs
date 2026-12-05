//! Scripted IMAP and SMTP servers on loopback, for tests here and in the mail tab's.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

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

fn serve_imap(
    s: std::net::TcpStream,
    answer: &(impl Fn(&str) -> Vec<String> + ?Sized),
    seen: &Mutex<Vec<String>>,
) {
    {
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
    }
}

/// A scripted SMTP server on loopback offering `auth` (e.g. `PLAIN LOGIN`); logs what it is sent.
pub fn fake_smtp(auth: &'static str, accept: bool) -> (Server, Arc<Mutex<Vec<String>>>) {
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

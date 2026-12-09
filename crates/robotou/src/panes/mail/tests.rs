use std::io::Write as _;
use std::net::TcpStream;
use std::sync::OnceLock;

use robotou_mail::testing::{fake_imap, fake_smtp, fake_token_server};
use url::Url;

use super::*;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn press(p: &mut MailPane, code: KeyCode) -> Handled {
    p.handle_key(key(code), &mut Ctx::new())
}

fn ctrl(p: &mut MailPane, c: char) {
    p.handle_key(
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL),
        &mut Ctx::new(),
    );
}

fn typed(p: &mut MailPane, text: &str) {
    for c in text.chars() {
        press(p, KeyCode::Char(c));
    }
}

fn text(p: &MailPane) -> String {
    let (lines, _) = p.lines(100);
    lines
        .iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Ticks until `done` holds (the accounts' threads answer), for up to ten seconds.
fn wait(p: &mut MailPane, what: &str, done: impl Fn(&MailPane) -> bool) {
    for _ in 0..1000 {
        p.tick();
        if done(p) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("waited for {what}:\n{}", text(p));
}

fn no_browser(_: &str) -> bool {
    false
}

/// A pane with a new, open vault in `dir`.
fn opened(dir: &std::path::Path) -> MailPane {
    let mut p = MailPane::with(
        Some(dir.join("mail/accounts.json")),
        Cost::MIN,
        Clipboard::internal_only(),
    );
    p.open_url = no_browser;
    assert!(text(&p).contains("New mail vault"));
    typed(&mut p, "long passphrase");
    press(&mut p, KeyCode::Enter);
    typed(&mut p, "long passphrase");
    press(&mut p, KeyCode::Enter);
    p.settle();
    assert!(text(&p).contains("No accounts yet"), "{}", text(&p));
    p
}

#[test]
fn compose_suggestions_keep_navigation_and_take_escape_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = opened(dir.path());
    let reading = Reading {
        account: 0,
        folder: String::new(),
        uid: 1,
        raw: Vec::new(),
        message: Box::new(Message {
            from: ["alice", "amy", "ann"]
                .into_iter()
                .map(|name| message::Mailbox {
                    name: String::new(),
                    address: format!("{name}@example.com"),
                })
                .collect(),
            ..Message::default()
        }),
        has_page: false,
        scroll: 0,
        save: None,
    };
    p.compose(0, Draft::default(), Some(Box::new(reading)));

    typed(&mut p, "a");
    press(&mut p, KeyCode::Down);
    press(&mut p, KeyCode::Tab);
    let View::Compose(compose) = &mut p.open_mut().unwrap().view else {
        panic!("not composing");
    };
    assert_eq!(compose.form.get(TO), "amy@example.com");
    compose.form.set(TO, "a");
    compose.form.set_values(
        TO,
        [
            "alice@example.com".to_string(),
            "amy@example.com".to_string(),
        ],
        true,
    );

    press(&mut p, KeyCode::Esc);
    let View::Compose(compose) = &mut p.open_mut().unwrap().view else {
        panic!("Esc bypassed the suggestion list");
    };
    assert!(!compose.form.focused_suggestions_open());
}

#[test]
fn compose_suggestion_click_accepts_the_visible_address() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = opened(dir.path());
    let reading = Reading {
        account: 0,
        folder: String::new(),
        uid: 1,
        raw: Vec::new(),
        message: Box::new(Message {
            from: ["alice", "amy"]
                .into_iter()
                .map(|name| message::Mailbox {
                    name: String::new(),
                    address: format!("{name}@example.com"),
                })
                .collect(),
            ..Message::default()
        }),
        has_page: false,
        scroll: 0,
        save: None,
    };
    p.compose(0, Draft::default(), Some(Box::new(reading)));
    typed(&mut p, "a");
    let area = Rect::new(0, 0, 80, 15);
    let mut buf = Buffer::empty(area);
    p.render(area, &mut buf, true, &mut Vec::new());
    let needle: Vec<char> = "amy@example.com".chars().collect();
    let (column, row) = (0..area.height)
        .find_map(|row| {
            let cells: Vec<char> = (0..area.width)
                .map(|column| buf[(column, row)].symbol().chars().next().unwrap_or(' '))
                .collect();
            cells
                .windows(needle.len())
                .position(|window| window == needle)
                .map(|column| (column as u16, row))
        })
        .expect("amy suggestion is visible");

    p.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        },
        &mut Ctx::new(),
    );

    let State::Open(open) = &p.state else {
        panic!("mail is not open");
    };
    let View::Compose(compose) = &open.view else {
        panic!("not composing");
    };
    assert_eq!(compose.form.get(TO), "amy@example.com");
}

#[test]
fn an_open_message_has_no_scrollbar() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = opened(dir.path());
    p.open_mut().unwrap().view = View::Read(Box::new(Reading {
        account: 0,
        folder: String::new(),
        uid: 1,
        raw: Vec::new(),
        message: Box::new(Message {
            text: "body\n".repeat(30),
            ..Message::default()
        }),
        has_page: false,
        scroll: 0,
        save: None,
    }));
    let area = Rect::new(0, 0, 80, 10);
    let mut buf = Buffer::empty(area);
    let mut scrollbars = Vec::new();

    p.render(area, &mut buf, true, &mut scrollbars);

    assert!(scrollbars.is_empty());
}

fn form(p: &mut MailPane) -> &mut Form {
    match &mut p.open_mut().unwrap().view {
        View::AddAccount(f) => f,
        _ => panic!("not the account form"),
    }
}

const MAIL: &str = "From: Ann <ann@example.com>\r\nTo: me@example.com\r\n\
    Subject: Lunch\r\nDate: Thu, 03 Dec 2026 10:00:00 +0000\r\n\
    Message-ID: <m1@example.com>\r\n\r\nNoon?\r\n";

fn imap_answers(c: &str) -> Vec<String> {
    let header = MAIL.split("\r\n\r\n").next().unwrap().to_string() + "\r\n\r\n";
    if c.starts_with("LIST") {
        vec![
            r#"* LIST () "/" "INBOX""#.into(),
            r#"* LIST (\Sent) "/" "Sent""#.into(),
            r#"* LIST (\Trash) "/" "Trash""#.into(),
        ]
    } else if c.starts_with("SELECT") {
        vec!["* 1 EXISTS".into()]
    } else if c.starts_with("FETCH") {
        vec![format!(
            "* 1 FETCH (UID 7 FLAGS () RFC822.SIZE 200 BODY[HEADER] {{{}}}\r\n{header})",
            header.len()
        )]
    } else if c.starts_with("UID FETCH") {
        vec![format!(
            "* 1 FETCH (UID 7 BODY[] {{{}}}\r\n{MAIL})",
            MAIL.len()
        )]
    } else if c.starts_with("CAPABILITY") {
        vec!["* CAPABILITY IMAP4rev1 MOVE".into()]
    } else if c.starts_with("AUTHENTICATE") {
        vec!["+ ".into()]
    } else {
        vec![]
    }
}

#[test]
fn an_account_is_added_then_mail_is_read_answered_and_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (imap, imap_log) = fake_imap(imap_answers);
    let (smtp, smtp_log) = fake_smtp("PLAIN", true);
    let mut p = opened(dir.path());

    press(&mut p, KeyCode::Char('A'));
    typed(&mut p, "me@example.com");
    press(&mut p, KeyCode::Tab);
    // The servers are guessed from the domain; here they are the fakes.
    assert_eq!(form(&mut p).get(IMAP_HOST), "imap.example.com");
    assert_eq!(form(&mut p).get(LOGIN), "me@example.com");
    let f = form(&mut p);
    f.set(IMAP_HOST, "127.0.0.1");
    f.set(IMAP_PORT, &imap.port.to_string());
    f.choose(IMAP_SECURITY, PLAIN);
    f.set(SMTP_HOST, "127.0.0.1");
    f.set(SMTP_PORT, &smtp.port.to_string());
    f.choose(SMTP_SECURITY, PLAIN);
    // Ctrl+S without a password says so and keeps the form.
    ctrl(&mut p, 's');
    assert!(text(&p).contains("fill in the password"), "{}", text(&p));
    form(&mut p).set(PASSWORD, "pw-secret");
    ctrl(&mut p, 's');

    wait(&mut p, "the inbox", |p| text(p).contains("Lunch"));
    let shown = text(&p);
    assert!(shown.contains("me@example.com ▸ INBOX"), "{shown}");
    assert!(shown.contains("● ") && shown.contains("Ann"), "{shown}");
    assert_eq!(p.title(), "Mail (1 unread)");
    let disk = std::fs::read_to_string(dir.path().join("mail/accounts.json")).unwrap();
    assert!(!disk.contains("pw-secret") && !disk.contains("me@example.com"));

    // Enter reads it, and it is then read.
    press(&mut p, KeyCode::Enter);
    wait(&mut p, "the message", |p| text(p).contains("Noon?"));
    assert!(text(&p).contains("Ann <ann@example.com>"));
    assert_eq!(p.title(), "Mail");

    // r answers it; Ctrl+S sends it, and a copy is kept in Sent.
    press(&mut p, KeyCode::Char('r'));
    let shown = text(&p);
    assert!(shown.contains("New message from me@example.com"), "{shown}");
    assert!(
        shown.contains("Re: Lunch") && shown.contains("> Noon?"),
        "{shown}"
    );
    typed(&mut p, "Yes.");
    ctrl(&mut p, 's');
    wait(&mut p, "sending", |p| text(p).contains("sent"));
    // Back to the message read before.
    assert!(text(&p).contains("Noon?"));
    let smtp_log = smtp_log.lock().unwrap().join("\n");
    assert!(smtp_log.contains("RCPT TO:<ann@example.com>"), "{smtp_log}");
    assert!(
        smtp_log.contains("In-Reply-To: <m1@example.com>"),
        "{smtp_log}"
    );
    assert!(smtp_log.contains("Yes."), "{smtp_log}");
    wait(&mut p, "the copy in Sent", |_| {
        imap_log
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("APPEND \"Sent\""))
    });

    // d asks first; y moves it to the trash.
    press(&mut p, KeyCode::Char('d'));
    assert!(text(&p).contains("Delete this message?"));
    press(&mut p, KeyCode::Char('n'));
    assert!(text(&p).contains("kept"));
    press(&mut p, KeyCode::Char('d'));
    press(&mut p, KeyCode::Char('y'));
    wait(&mut p, "the move", |p| {
        text(p).contains("moved to the trash")
    });
    assert!(!text(&p).contains("Lunch"));
    let log = imap_log.lock().unwrap().join("\n");
    assert!(log.contains("UID STORE 7 +FLAGS.SILENT (\\Seen)"), "{log}");
    assert!(log.contains("UID MOVE 7 \"Trash\""), "{log}");

    // L locks; the passphrase brings the account back.
    press(&mut p, KeyCode::Char('L'));
    assert_eq!(p.title(), "Mail (locked)");
    typed(&mut p, "long passphrase");
    press(&mut p, KeyCode::Enter);
    p.settle();
    assert!(text(&p).contains("unlocked: 1 accounts"), "{}", text(&p));
}

#[test]
fn the_form_fills_known_servers_and_asks_for_what_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = opened(dir.path());
    press(&mut p, KeyCode::Char('A'));
    typed(&mut p, "someone@outlook.com");
    press(&mut p, KeyCode::Enter);
    let f = form(&mut p);
    assert_eq!(f.get(IMAP_HOST), "outlook.office365.com");
    assert_eq!(f.get(SMTP_SECURITY), STARTTLS);
    // Outlook takes no passwords: Microsoft sign-in is chosen, and it needs a client ID.
    assert_eq!(f.get(SIGN_IN), MICROSOFT);
    assert!(f.fields.iter().any(|x| x.label == PASSWORD && x.hidden));
    // Without one, Thunderbird's public ID signs in.
    ctrl(&mut p, 's');
    let shown = text(&p);
    assert!(shown.contains("Signing in with Microsoft"), "{shown}");
    assert!(
        shown.contains(&format!("client_id={}", oauth::THUNDERBIRD_MICROSOFT)),
        "{shown}"
    );
    // A pasted address from another sign-in is refused, back in the form.
    typed(&mut p, "https://localhost/?code=c&state=forged");
    press(&mut p, KeyCode::Enter);
    wait(&mut p, "the refusal", |p| text(p).contains("did not match"));
    assert!(text(&p).contains("Add a mail account"));
    // Esc leaves the form; nothing was added.
    press(&mut p, KeyCode::Esc);
    assert!(text(&p).contains("No accounts yet"));
    // A paste goes to the field being typed.
    press(&mut p, KeyCode::Char('A'));
    p.run_command("mail.paste", &["me@gmail.com\n".into()], &mut Ctx::new());
    press(&mut p, KeyCode::Tab);
    assert_eq!(form(&mut p).get(IMAP_HOST), "imap.gmail.com");
}

static TOKEN_URL: OnceLock<String> = OnceLock::new();

fn fake_endpoints(_: Provider) -> oauth::Endpoints {
    oauth::Endpoints {
        authorize: "https://login.example/authorize".into(),
        token: TOKEN_URL.get().unwrap().clone(),
    }
}

/// A browser that signs in at once: back to the loopback address with a code.
fn fake_browser(url: &str) -> bool {
    let url = Url::parse(url).unwrap();
    let get = |k: &str| {
        url.query_pairs()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.into_owned())
            .unwrap()
    };
    let port = get("redirect_uri").rsplit(':').next().unwrap().to_string();
    let state = get("state");
    std::thread::spawn(move || {
        let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        write!(s, "GET /?code=c0de&state={state} HTTP/1.1\r\n\r\n").unwrap();
    });
    true
}

#[test]
fn microsoft_sign_in_goes_through_the_browser_and_keeps_the_refresh_token() {
    TOKEN_URL.get_or_init(|| {
        fake_token_server(r#"{"access_token":"at","refresh_token":"rt-kept","expires_in":3600}"#)
    });
    let dir = tempfile::tempdir().unwrap();
    let (imap, imap_log) = fake_imap(imap_answers);
    let mut p = opened(dir.path());
    p.open_url = fake_browser;
    p.endpoints = fake_endpoints;
    press(&mut p, KeyCode::Char('A'));
    typed(&mut p, "me@outlook.com");
    press(&mut p, KeyCode::Tab);
    let f = form(&mut p);
    f.set(CLIENT_ID, "my-app");
    f.set(IMAP_HOST, "127.0.0.1");
    f.set(IMAP_PORT, &imap.port.to_string());
    f.choose(IMAP_SECURITY, PLAIN);
    ctrl(&mut p, 's');
    wait(&mut p, "the inbox", |p| text(p).contains("Lunch"));
    let log = imap_log.lock().unwrap().join("\n");
    assert!(log.contains("AUTHENTICATE XOAUTH2"), "{log}");
    let open = p.open_mut().unwrap();
    match &open.vault.accounts[0].auth {
        Auth::OAuth2 {
            provider,
            client_id,
            refresh_token,
            ..
        } => {
            assert_eq!(*provider, Provider::Microsoft);
            assert_eq!(client_id, "my-app");
            assert_eq!(refresh_token.as_str(), "rt-kept");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_attachment_collision_keeps_a_path_completion_field() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("replacement.txt");
    std::fs::write(&file, "").unwrap();
    let mut field = attachment_path_field(&dir.path().join("replace").display().to_string());
    field.key(&KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
    let start = std::time::Instant::now();
    while !field.poll_suggestions() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(field
        .suggestions
        .candidates()
        .iter()
        .any(|candidate| candidate.value == file.display().to_string()));
}

#[test]
fn file_names_from_mail_cannot_leave_the_folder() {
    assert_eq!(safe_file_name("../../.bashrc"), "bashrc");
    assert_eq!(safe_file_name("a\\b:c.pdf"), "b_c.pdf");
    assert_eq!(safe_file_name(".."), "attachment");
    assert_eq!(fit("abcdef", 4), "abc…");
    assert_eq!(fit("张三李四", 5), "张三…");
}

#[test]
fn a_message_that_fails_to_send_is_kept_to_try_again() {
    let dir = tempfile::tempdir().unwrap();
    let (imap, _) = fake_imap(imap_answers);
    let mut p = opened(dir.path());
    press(&mut p, KeyCode::Char('A'));
    typed(&mut p, "me@example.com");
    press(&mut p, KeyCode::Tab);
    let f = form(&mut p);
    f.set(IMAP_HOST, "127.0.0.1");
    f.set(IMAP_PORT, &imap.port.to_string());
    f.choose(IMAP_SECURITY, PLAIN);
    // Nothing listens on the SMTP port.
    f.set(SMTP_HOST, "127.0.0.1");
    f.set(SMTP_PORT, "9");
    f.choose(SMTP_SECURITY, PLAIN);
    f.set(PASSWORD, "pw");
    ctrl(&mut p, 's');
    wait(&mut p, "the inbox", |p| text(p).contains("Lunch"));

    press(&mut p, KeyCode::Char('c'));
    typed(&mut p, "ann@example.com");
    for _ in 0..4 {
        press(&mut p, KeyCode::Tab);
    }
    typed(&mut p, "Draft text");
    ctrl(&mut p, 's');
    // Esc while it is sent does not leave it.
    press(&mut p, KeyCode::Esc);
    assert!(
        text(&p).contains("Sending from me@example.com"),
        "{}",
        text(&p)
    );
    wait(&mut p, "the failure", |p| text(p).contains("not sent"));
    let shown = text(&p);
    assert!(
        shown.contains("New message from") && shown.contains("Draft text"),
        "{shown}"
    );
    // A recipient that is not an address is caught before anything is sent.
    match &mut p.open_mut().unwrap().view {
        View::Compose(c) => c.form.set(TO, "ann"),
        _ => unreachable!(),
    }
    ctrl(&mut p, 's');
    assert!(
        text(&p).contains("not sent: not an address: ann"),
        "{}",
        text(&p)
    );
}

#[test]
fn without_a_client_id_microsoft_uses_thunderbirds_and_a_pasted_address_finishes() {
    TOKEN_URL.get_or_init(|| {
        fake_token_server(r#"{"access_token":"at","refresh_token":"rt-kept","expires_in":3600}"#)
    });
    let dir = tempfile::tempdir().unwrap();
    let (imap, _) = fake_imap(imap_answers);
    let mut p = opened(dir.path());
    p.endpoints = fake_endpoints;
    press(&mut p, KeyCode::Char('A'));
    typed(&mut p, "me@outlook.com");
    press(&mut p, KeyCode::Tab);
    let f = form(&mut p);
    f.set(IMAP_HOST, "127.0.0.1");
    f.set(IMAP_PORT, &imap.port.to_string());
    f.choose(IMAP_SECURITY, PLAIN);
    ctrl(&mut p, 's');
    // No browser here: the address the browser would end on is pasted instead.
    let url = match &p.open_mut().unwrap().view {
        View::SigningIn(s) => Url::parse(&s.url).unwrap(),
        _ => panic!("not signing in"),
    };
    let state = url
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    p.run_command(
        "mail.paste",
        &[format!("https://localhost/?code=c0de&state={state}")],
        &mut Ctx::new(),
    );
    press(&mut p, KeyCode::Enter);
    wait(&mut p, "the inbox", |p| text(p).contains("Lunch"));
    match &p.open_mut().unwrap().vault.accounts[0].auth {
        Auth::OAuth2 { client_id, .. } => assert_eq!(client_id, oauth::THUNDERBIRD_MICROSOFT),
        other => panic!("{other:?}"),
    }
}

/// Another mail pane on `p`'s vault, opened by the key `p` unlocked: the panel or a tab.
fn sibling(p: &MailPane, part: Option<serde_json::Value>) -> MailPane {
    let mut q = MailPane::with(p.path.clone(), Cost::MIN, Clipboard::internal_only())
        .sharing(p.keyring.clone(), None);
    q.open_url = no_browser;
    match part {
        Some(state) => q.set_state(&state),
        None => q.part = Part::Panel,
    }
    wait(&mut q, "the shared key", |q| {
        matches!(q.state, State::Open(_))
    });
    q
}

/// The commands a key asked the app to run.
fn asked(p: &mut MailPane, code: KeyCode) -> Vec<(String, Vec<String>)> {
    let mut ctx = Ctx::new();
    p.handle_key(key(code), &mut ctx);
    ctx.take_requests()
        .into_iter()
        .filter_map(|r| match r {
            robotou_core::pane::Request::Run { command, args } => Some((command.0, args)),
            _ => None,
        })
        .collect()
}

fn ask(command: &str, args: &[&str]) -> Vec<(String, Vec<String>)> {
    vec![(
        command.to_string(),
        args.iter().map(|a| a.to_string()).collect(),
    )]
}

#[test]
fn the_panel_says_what_the_one_mail_tab_shows() {
    let dir = tempfile::tempdir().unwrap();
    let (imap, _) = fake_imap(imap_answers);
    let (smtp, _) = fake_smtp("PLAIN", true);
    let mut p = opened(dir.path());
    press(&mut p, KeyCode::Char('A'));
    typed(&mut p, "me@example.com");
    press(&mut p, KeyCode::Tab);
    let f = form(&mut p);
    f.set(IMAP_HOST, "127.0.0.1");
    f.set(IMAP_PORT, &imap.port.to_string());
    f.choose(IMAP_SECURITY, PLAIN);
    f.set(SMTP_HOST, "127.0.0.1");
    f.set(SMTP_PORT, &smtp.port.to_string());
    f.choose(SMTP_SECURITY, PLAIN);
    f.set(PASSWORD, "pw-secret");
    ctrl(&mut p, 's');
    wait(&mut p, "the inbox", |p| text(p).contains("Lunch"));

    // The panel: the account and its folders, opened by the key the first pane unlocked.
    let mut panel = sibling(&p, None);
    assert_eq!(panel.kind(), PaneKind::MailPanel);
    wait(&mut panel, "the folders", |q| text(q).contains("Trash"));
    let shown = text(&panel);
    assert!(shown.contains("▾ me@example.com"), "{shown}");
    assert!(shown.contains("+ add account"), "{shown}");
    press(&mut panel, KeyCode::Down);
    assert_eq!(
        asked(&mut panel, KeyCode::Enter),
        ask("mail.open_folder", &["me@example.com", "INBOX"])
    );
    assert_eq!(
        asked(&mut panel, KeyCode::Char('c')),
        ask("mail.compose", &["me@example.com"])
    );
    // The panel's toolbar writes from the selected account; the tab has none in a list.
    let tools = panel.toolbar();
    assert_eq!(tools.len(), 2);
    assert!(tools.iter().all(|t| t.enabled));
    let mut ctx = Ctx::new();
    assert!(panel.run_command("mail.write", &[], &mut ctx));
    let runs: Vec<_> = ctx
        .take_requests()
        .into_iter()
        .filter_map(|r| match r {
            robotou_core::pane::Request::Run { command, args } => Some((command.0, args)),
            _ => None,
        })
        .collect();
    assert_eq!(runs, ask("mail.compose", &["me@example.com"]));
    assert!(panel.run_command("mail.refresh", &[], &mut Ctx::new()));
    // Left goes up to the account; Enter there folds it.
    press(&mut panel, KeyCode::Left);
    press(&mut panel, KeyCode::Enter);
    assert!(!text(&panel).contains("Trash"));
    assert!(text(&panel).contains("▸ me@example.com"));

    // The tab, from its saved state, does it all in place.
    let state = serde_json::json!({"account": "me@example.com", "folder": "Sent"});
    let mut tab = sibling(&p, Some(state.clone()));
    wait(&mut tab, "the folder", |q| text(q).contains("Lunch"));
    assert!(text(&tab).contains("me@example.com ▸ Sent"));
    assert_eq!(tab.save_state(), state);
    assert!(tab.toolbar().is_empty());
    assert!(!tab.run_command("mail.write", &[], &mut Ctx::new()));
    let go = |tab: &mut MailPane, command: &str, args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        assert!(tab.run_command(command, &args, &mut Ctx::new()));
    };
    go(&mut tab, "mail.open_folder", &["me@example.com", "INBOX"]);
    assert_eq!(tab.save_state()["folder"], "INBOX");
    wait(&mut tab, "the inbox", |q| text(q).contains("Lunch"));
    assert_eq!(asked(&mut tab, KeyCode::Enter), []);
    wait(&mut tab, "the message", |q| text(q).contains("Noon?"));
    assert!(tab.wants_esc());
    press(&mut tab, KeyCode::Esc);
    assert!(text(&tab).contains("▸ INBOX"), "{}", text(&tab));
    go(
        &mut tab,
        "mail.open_message",
        &["me@example.com", "INBOX", "7"],
    );
    wait(&mut tab, "the message", |q| text(q).contains("Noon?"));

    // A reply is kept when the panel asks for something else; discarded, the tab goes there.
    go(
        &mut tab,
        "mail.compose",
        &["me@example.com", "INBOX", "7", "reply"],
    );
    wait(&mut tab, "the draft", |q| text(q).contains("Re: Lunch"));
    assert!(text(&tab).contains("> Noon?"), "{}", text(&tab));
    assert_eq!(tab.unsaved_files().len(), 1);
    go(&mut tab, "mail.open_folder", &["me@example.com", "Sent"]);
    let shown = text(&tab);
    assert!(shown.contains("finish this first") && shown.contains("Re: Lunch"));
    press(&mut tab, KeyCode::Esc);
    press(&mut tab, KeyCode::Char('y'));
    go(&mut tab, "mail.open_folder", &["me@example.com", "Sent"]);
    assert!(text(&tab).contains("▸ Sent"), "{}", text(&tab));
    go(&mut tab, "mail.compose", &["me@example.com"]);
    assert!(text(&tab).contains("New message from me@example.com"));
    go(&mut tab, "mail.add_account", &[]);
    assert!(text(&tab).contains("Add a mail account"));
    go(&mut tab, "mail.open_folder", &["gone@example.com", "INBOX"]);
    assert!(text(&tab).contains("no longer in the mail vault"));
    drop(tab);

    // Removed in the panel: the vault on disk loses it, and the other pane follows.
    press(&mut panel, KeyCode::Home);
    press(&mut panel, KeyCode::Char('X'));
    press(&mut panel, KeyCode::Char('y'));
    assert!(
        text(&panel).contains("removed me@example.com"),
        "{}",
        text(&panel)
    );
    wait(&mut p, "the account to go", |p| {
        text(p).contains("No accounts yet")
    });
}

/// The addresses given to [`page_browser`].
static PAGES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn page_browser(url: &str) -> bool {
    PAGES.lock().unwrap().push(url.to_string());
    true
}

#[test]
fn a_message_with_html_is_shown_in_the_browser() {
    fn answers(c: &str) -> Vec<String> {
        if !c.starts_with("UID FETCH") {
            return imap_answers(c);
        }
        let mail = "Subject: Page\r\nContent-Type: text/html\r\n\r\n<p>Hi <b>you</b></p>\r\n";
        vec![format!(
            "* 1 FETCH (UID 7 BODY[] {{{}}}\r\n{mail})",
            mail.len()
        )]
    }
    for (answers, has_page) in [
        (answers as fn(&str) -> Vec<String>, true),
        (imap_answers, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (imap, _) = fake_imap(answers);
        let mut p = opened(dir.path());
        p.open_url = page_browser;
        press(&mut p, KeyCode::Char('A'));
        typed(&mut p, "me@example.com");
        press(&mut p, KeyCode::Tab);
        let f = form(&mut p);
        f.set(IMAP_HOST, "127.0.0.1");
        f.set(IMAP_PORT, &imap.port.to_string());
        f.choose(IMAP_SECURITY, PLAIN);
        f.set(PASSWORD, "pw-secret");
        ctrl(&mut p, 's');
        wait(&mut p, "the inbox", |p| text(p).contains("Lunch"));
        press(&mut p, KeyCode::Enter);
        wait(&mut p, "the message", |p| p.wants_esc());
        assert_eq!(p.toolbar().len(), usize::from(has_page));
        press(&mut p, KeyCode::Char('o'));
        assert!(p.wants_esc(), "the message stays");
        let shown = text(&p);
        if has_page {
            assert!(shown.contains("without pictures"), "{shown}");
            assert!(p.run_command("mail.page", &[], &mut Ctx::new()));
        } else {
            assert!(shown.contains("text only"), "{shown}");
        }
    }
    let pages = PAGES.lock().unwrap();
    assert_eq!(pages.len(), 2);
    assert!(pages.iter().all(|u| u.starts_with("http://127.0.0.1:")));
}

/// New tokens that come while a message is written neither move the accounts under it nor bring
/// back one removed in the panel.
#[test]
fn a_message_being_written_keeps_its_account() {
    let dir = tempfile::tempdir().unwrap();
    let (imap, _) = fake_imap(imap_answers);
    let mut p = opened(dir.path());
    for address in ["first@example.com", "second@example.com"] {
        press(&mut p, KeyCode::Char('A'));
        typed(&mut p, address);
        press(&mut p, KeyCode::Tab);
        let f = form(&mut p);
        f.set(IMAP_HOST, "127.0.0.1");
        f.set(IMAP_PORT, &imap.port.to_string());
        f.choose(IMAP_SECURITY, PLAIN);
        f.set(PASSWORD, "pw-secret");
        ctrl(&mut p, 's');
    }
    let first = p.open_mut().unwrap().vault.accounts[0].clone();
    let second = p.open_mut().unwrap().vault.accounts[1].clone();
    press(&mut p, KeyCode::Char('c'));
    assert!(text(&p).contains("New message from second@example.com"));

    let mut panel = sibling(&p, None);
    press(&mut panel, KeyCode::Home);
    press(&mut panel, KeyCode::Char('X'));
    press(&mut panel, KeyCode::Char('y'));
    for (index, account) in [(0, first), (1, second)] {
        p.take_reply(index, Reply::Account(Box::new(account)));
        assert!(text(&p).contains("New message from second@example.com"));
    }
    press(&mut p, KeyCode::Esc);
    p.tick();
    let left = |p: &mut MailPane| -> Vec<String> {
        let accounts = &p.open_mut().unwrap().vault.accounts;
        accounts.iter().map(|a| a.address.clone()).collect()
    };
    assert_eq!(left(&mut p), ["second@example.com"]);
    assert_eq!(left(&mut sibling(&p, None)), ["second@example.com"]);
}

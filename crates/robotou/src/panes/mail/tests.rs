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

fn ctrl_enter(p: &mut MailPane) {
    p.handle_key(
        KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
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

fn gui_available() -> bool {
    true
}

fn web_app_window(_: &str) -> crate::mail_web::LaunchMode {
    crate::mail_web::LaunchMode::AppWindow("test-browser".into())
}

#[test]
fn web_mail_launch_reuses_the_server_and_lock_stops_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    pane.detect_gui = gui_available;
    pane.launch_web = web_app_window;

    assert!(pane.open_web_mail());
    let port = pane.web_server.as_ref().unwrap().port();
    assert!(pane.open_web_mail());
    assert_eq!(pane.web_server.as_ref().unwrap().port(), port);

    pane.lock_on_purpose();
    assert!(pane.web_server.is_none());
    assert!(matches!(pane.state, State::Locked(_)));
}

#[test]
fn unavailable_web_mail_keeps_the_tui_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    assert!(!pane.open_web_mail());
    assert!(matches!(pane.state, State::Open(_)));
    assert!(text(&pane).contains("using the terminal view"));
}

fn marked_mail_pane() -> (MailPane, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    marked_mail_pane_with(false)
}

fn marked_mail_pane_with(
    fail_unread: bool,
) -> (MailPane, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    marked_mail_pane_server(fail_unread, 9)
}

fn marked_mail_pane_server(
    fail_unread: bool,
    server_validity: u32,
) -> (MailPane, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let dir = tempfile::tempdir().unwrap();
    let (imap, log) = fake_imap(move |command| {
        if fail_unread && command.starts_with("UID STORE 1 -FLAGS") {
            vec!["!NO refused unread".into()]
        } else if command.starts_with("SELECT") {
            vec![
                "* 3 EXISTS".into(),
                format!("* OK [UIDVALIDITY {server_validity}] ok"),
            ]
        } else if command.starts_with("CAPABILITY") {
            vec!["* CAPABILITY IMAP4rev1 MOVE".into()]
        } else {
            Vec::new()
        }
    });
    let (smtp, _) = fake_smtp("PLAIN", true);
    let account = Account {
        address: "me@example.com".into(),
        display_name: String::new(),
        login: "me@example.com".into(),
        imap,
        smtp,
        auth: Auth::Password {
            password: Zeroizing::new("pw".into()),
        },
    };
    let mut pane = opened(dir.path());
    let open = pane.open_mut().unwrap();
    open.vault.accounts.push(account.clone());
    let mut box_ = Mailbox::open_on(account, "INBOX", false, false);
    box_.uid_validity = 9;
    box_.total = 3;
    box_.folders = vec![
        Folder {
            name: "INBOX".into(),
            shown: "INBOX".into(),
            role: Some(Role::Inbox),
        },
        Folder {
            name: "Archive".into(),
            shown: "Archive".into(),
            role: Some(Role::Archive),
        },
        Folder {
            name: "Trash".into(),
            shown: "Trash".into(),
            role: Some(Role::Trash),
        },
    ];
    box_.messages = (1..=3)
        .rev()
        .map(|uid| Summary {
            uid,
            from: format!("sender {uid}"),
            subject: format!("message {uid}"),
            date: 0,
            seen: uid == 1,
            flagged: false,
            answered: false,
            size: 10,
            ..Summary::default()
        })
        .collect();
    open.boxes.push(box_);
    (pane, log)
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
fn message_list_uses_the_files_marking_keys_and_mouse() {
    let (mut pane, _) = marked_mail_pane();
    press(&mut pane, KeyCode::Char(' '));
    assert_eq!(pane.open_mut().unwrap().boxes[0].marks.len(), 1);
    assert_eq!(pane.open_mut().unwrap().boxes[0].cursor.selected, 1);
    pane.handle_key(
        KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT),
        &mut Ctx::new(),
    );
    ctrl(&mut pane, 'a');
    assert_eq!(pane.open_mut().unwrap().boxes[0].marks.len(), 3);
    assert!(pane.title().contains("3 marked"));

    let (_, selected) = pane.lines(100);
    let first = selected.unwrap() - pane.open_mut().unwrap().boxes[0].cursor.selected;
    let mut click =
        crate::panes::list::mouse_at(MouseEventKind::Down(MouseButton::Left), first as u16);
    click.modifiers = KeyModifiers::CONTROL;
    pane.handle_mouse(click, &mut Ctx::new());
    assert_eq!(pane.open_mut().unwrap().boxes[0].marks.len(), 2);
    pane.handle_mouse(
        crate::panes::list::click_at((first + 1) as u16),
        &mut Ctx::new(),
    );
    assert!(pane.open_mut().unwrap().boxes[0].marks.is_empty());
}

#[test]
fn marked_mail_actions_use_one_uid_set_and_one_question() {
    let (mut pane, log) = marked_mail_pane();
    ctrl(&mut pane, 'a');
    press(&mut pane, KeyCode::Char('d'));
    assert!(text(&pane).contains("Delete 3 marked messages?"));
    press(&mut pane, KeyCode::Char('y'));
    wait(&mut pane, "the marked delete", |pane| {
        text(pane).contains("3 done, 0 not done")
    });
    let log = log.lock().unwrap().clone();
    let moves: Vec<&String> = log
        .iter()
        .filter(|command| command.starts_with("UID MOVE"))
        .collect();
    assert_eq!(moves.len(), 1, "{log:?}");
    assert!(moves[0].contains("3,2,1"), "{moves:?}");
    assert!(pane.open_mut().unwrap().boxes[0].marks.is_empty());
}

#[test]
fn marked_read_and_move_are_batched_by_uid_set() {
    let (mut pane, log) = marked_mail_pane();
    ctrl(&mut pane, 'a');
    press(&mut pane, KeyCode::Char('u'));
    wait(&mut pane, "the marked flags", |pane| {
        text(pane).contains("3 done, 0 not done")
    });
    let stores = log
        .lock()
        .unwrap()
        .iter()
        .filter(|command| command.starts_with("UID STORE"))
        .count();
    assert_eq!(stores, 2, "read and unread messages need one UID set each");

    ctrl(&mut pane, 'a');
    press(&mut pane, KeyCode::Char('m'));
    press(&mut pane, KeyCode::Down);
    press(&mut pane, KeyCode::Enter);
    assert!(text(&pane).contains("Move 3 messages?"));
    press(&mut pane, KeyCode::Char('y'));
    wait(&mut pane, "the marked move", |pane| {
        text(pane).contains("3 done, 0 not done")
    });
    let moves = log
        .lock()
        .unwrap()
        .iter()
        .filter(|command| command.starts_with("UID MOVE"))
        .count();
    assert_eq!(moves, 1);
}

#[test]
fn a_failed_uid_set_stays_marked_and_the_result_counts_it() {
    let (mut pane, _) = marked_mail_pane_with(true);
    ctrl(&mut pane, 'a');
    press(&mut pane, KeyCode::Char('u'));
    wait(&mut pane, "the partial flag result", |pane| {
        text(pane).contains("2 done, 1 not done")
    });
    let b = &pane.open_mut().unwrap().boxes[0];
    assert_eq!(b.marks.len(), 1);
    assert!(b.marks.contains(&b.key(1)));
    assert!(text(&pane).contains("refused unread"));
}

#[test]
fn an_older_single_reply_does_not_complete_a_new_batch() {
    let (mut pane, _) = marked_mail_pane_with(true);
    pane.open_mut().unwrap().boxes[0].cursor.selected = 2;

    press(&mut pane, KeyCode::Char('s'));
    press(&mut pane, KeyCode::Char(' '));
    press(&mut pane, KeyCode::Char('u'));
    wait(&mut pane, "the unread failure", |pane| {
        text(pane).contains("0 done, 1 not done")
    });

    let b = &pane.open_mut().unwrap().boxes[0];
    assert!(
        b.messages
            .iter()
            .find(|message| message.uid == 1)
            .unwrap()
            .seen
    );
    assert!(b.marks.contains(&b.key(1)));
    assert!(text(&pane).contains("refused unread"));
}

#[test]
fn two_marked_mail_batches_keep_their_own_replies() {
    let (mut pane, _) = marked_mail_pane();
    {
        let b = &mut pane.open_mut().unwrap().boxes[0];
        b.marks.set([b.key(3)], None);
    }
    press(&mut pane, KeyCode::Char('u'));
    {
        let b = &mut pane.open_mut().unwrap().boxes[0];
        b.marks.set([b.key(2)], None);
    }
    press(&mut pane, KeyCode::Char('u'));
    wait(
        &mut pane,
        "both marked flag batches",
        |pane| matches!(&pane.state, State::Open(open) if open.bulks.is_empty()),
    );

    let b = &pane.open_mut().unwrap().boxes[0];
    assert!(b
        .messages
        .iter()
        .filter(|message| message.uid == 2 || message.uid == 3)
        .all(|message| message.seen));
    assert!(b.marks.is_empty());
}

#[test]
fn a_changed_uidvalidity_refuses_the_whole_action() {
    let (mut pane, log) = marked_mail_pane_server(false, 10);
    press(&mut pane, KeyCode::Char(' '));
    press(&mut pane, KeyCode::Char('d'));
    press(&mut pane, KeyCode::Char('y'));
    wait(&mut pane, "the stale mailbox refusal", |pane| {
        text(pane).contains("the mailbox changed")
    });

    let b = &pane.open_mut().unwrap().boxes[0];
    assert_eq!(b.marks.len(), 1);
    assert!(log
        .lock()
        .unwrap()
        .iter()
        .all(|command| !command.starts_with("UID MOVE")));
}

#[test]
fn a_delete_question_keeps_the_uidvalidity_it_was_asked_under() {
    let (mut pane, log) = marked_mail_pane_server(false, 10);
    press(&mut pane, KeyCode::Char('d'));
    // A refresh reports the reset folder while the question is open.
    pane.open_mut().unwrap().boxes[0].uid_validity = 10;
    press(&mut pane, KeyCode::Char('y'));
    wait(&mut pane, "the stale mailbox refusal", |pane| {
        text(pane).contains("the mailbox changed")
    });
    assert!(log.lock().unwrap().iter().all(|command| {
        !command.starts_with("UID MOVE")
            && !command.starts_with("UID STORE")
            && !command.starts_with("EXPUNGE")
    }));
}

#[test]
fn opening_a_message_of_a_reset_mailbox_is_refused() {
    let (mut pane, log) = marked_mail_pane_server(false, 10);
    press(&mut pane, KeyCode::Enter);
    wait(&mut pane, "the stale mailbox refusal", |pane| {
        text(pane).contains("the mailbox changed")
    });
    assert!(log
        .lock()
        .unwrap()
        .iter()
        .all(|command| !command.starts_with("UID FETCH") && !command.starts_with("UID STORE")));
}

#[test]
fn changed_mail_marks_make_an_old_question_do_nothing() {
    let (mut pane, log) = marked_mail_pane();
    ctrl(&mut pane, 'a');
    press(&mut pane, KeyCode::Char('d'));
    let b = &mut pane.open_mut().unwrap().boxes[0];
    b.marks.toggle(b.key(3));
    press(&mut pane, KeyCode::Char('y'));
    assert!(text(&pane).contains("marks changed"), "{}", text(&pane));
    std::thread::sleep(Duration::from_millis(30));
    assert!(log
        .lock()
        .unwrap()
        .iter()
        .all(|command| !command.starts_with("UID MOVE")));
}

#[test]
fn marks_follow_uidvalidity_and_drop_missing_messages() {
    let (mut pane, _) = marked_mail_pane();
    ctrl(&mut pane, 'a');
    let open = pane.open_mut().unwrap();
    let b = &mut open.boxes[0];
    b.messages.pop();
    let existing: std::collections::HashSet<MailKey> = b.shown_keys().into_iter().collect();
    b.marks.retain(|key| existing.contains(key));
    assert_eq!(b.marks.len(), 2);
    b.uid_validity = 10;
    let existing: std::collections::HashSet<MailKey> = b.shown_keys().into_iter().collect();
    b.marks.retain(|key| existing.contains(key));
    assert!(b.marks.is_empty());
}

fn reading_pane(text: &str) -> (tempfile::TempDir, MailPane) {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    pane.open_mut().unwrap().view = View::Read(Box::new(Reading {
        account: 0,
        folder: String::new(),
        uid_validity: 0,
        uid: 1,
        raw: Vec::new(),
        message: Box::new(Message {
            text: text.to_string(),
            ..Message::default()
        }),
        has_page: false,
        scroll: 0,
        layout: ReadingLayout::default(),
        save: None,
    }));
    // The vault's "unlocked" line would take a row above the message.
    pane.message = None;
    (dir, pane)
}

fn draw_reading(pane: &mut MailPane, area: Rect) -> (String, Vec<robotou_core::ScrollbarRegion>) {
    let mut buf = Buffer::empty(area);
    let mut scrollbars = Vec::new();
    pane.render(area, &mut buf, true, &mut scrollbars);
    let text = (0..area.height)
        .map(|row| {
            (0..area.width)
                .map(|column| buf[(column, row)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    (text, scrollbars)
}

#[test]
fn an_open_message_has_a_scrollbar_only_past_an_exact_fit() {
    let area = Rect::new(0, 0, 80, 10);
    let (_dir, mut fitting) = reading_pane("1\n2\n3\n4\n5");
    let (_, bars) = draw_reading(&mut fitting, area);
    assert!(bars.is_empty());

    let (_dir, mut overflowing) = reading_pane("1\n2\n3\n4\n5\n6");
    let (_, bars) = draw_reading(&mut overflowing, area);
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].part, robotou_core::ScrollbarPart::MailRead);
}

#[test]
fn widening_a_message_at_the_end_clamps_its_first_body_row() {
    let body = "0123456789 ".repeat(20);
    let (_dir, mut pane) = reading_pane(&body);
    let narrow = Rect::new(0, 0, 20, 10);
    let (_, bars) = draw_reading(&mut pane, narrow);
    let bar = bars[0].bar;
    pane.set_scrollbar(robotou_core::ScrollbarPart::MailRead, bar.position.last());
    let (at_end, _) = draw_reading(&mut pane, narrow);
    assert!(at_end.contains("0123456789"), "{at_end}");

    let (wide, _) = draw_reading(&mut pane, Rect::new(0, 0, 240, 10));
    assert!(wide.contains("0123456789"), "{wide}");
    let View::Read(reading) = &pane.open_mut().unwrap().view else {
        panic!("not reading");
    };
    assert_eq!(reading.scroll, 0);
}

#[test]
fn message_wrapping_keeps_emoji_wide_and_combining_graphemes_whole() {
    let rows = |text, width| {
        wrap_body(text, width)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(rows("👩‍👩‍👧‍👦x", 2), ["👩‍👩‍👧‍👦", "x"]);
    assert_eq!(rows("界x", 2), ["界", "x"]);
    assert_eq!(rows("e\u{301}x", 1), ["e\u{301}", "x"]);
}

#[test]
fn a_message_is_rewrapped_only_when_its_content_width_changes() {
    let text = "body\n".repeat(10_000);
    let (_dir, mut pane) = reading_pane(&text);
    let area = Rect::new(0, 0, 80, 10);
    draw_reading(&mut pane, area);
    draw_reading(&mut pane, area);
    let first = match &pane.open_mut().unwrap().view {
        View::Read(reading) => reading.layout.rebuilds,
        _ => unreachable!(),
    };
    draw_reading(&mut pane, area);
    let same = match &pane.open_mut().unwrap().view {
        View::Read(reading) => reading.layout.rebuilds,
        _ => unreachable!(),
    };
    assert_eq!(same, first);
    draw_reading(&mut pane, Rect::new(0, 0, 100, 10));
    let wider = match &pane.open_mut().unwrap().view {
        View::Read(reading) => reading.layout.rebuilds,
        _ => unreachable!(),
    };
    assert_eq!(wider, same + 1);
}

#[test]
fn turning_scrollbars_off_leaves_the_message_full_width() {
    let (_dir, mut pane) = reading_pane("1234567890\n1234567890\n1234567890");
    let area = Rect::new(0, 0, 10, 7);
    robotou_core::scrollbar::set_enabled(false);
    let (screen, bars) = draw_reading(&mut pane, area);
    robotou_core::scrollbar::set_enabled(true);
    assert!(bars.is_empty());
    assert!(screen.contains("1234567890"), "{screen}");
}

#[test]
fn an_open_message_shows_the_delete_question_and_the_last_message_above_it() {
    let area = Rect::new(0, 0, 80, 15);
    let (_dir, mut pane) = reading_pane("body");
    pane.handle_key(key(KeyCode::Char('S')), &mut Ctx::new());
    let (screen, _) = draw_reading(&mut pane, area);
    assert!(
        screen.contains("this message has no attachments"),
        "{screen}"
    );

    pane.handle_key(key(KeyCode::Char('d')), &mut Ctx::new());
    let (screen, _) = draw_reading(&mut pane, area);
    assert!(pane.open_mut().unwrap().confirm.is_some());
    assert!(screen.contains("Delete this message?"), "{screen}");
}

#[test]
fn the_first_frame_of_a_long_message_leaves_the_bar_its_own_column() {
    let (_dir, mut pane) = reading_pane(&"abcdefghijklmnopqrst\n".repeat(20));
    let (screen, bars) = draw_reading(&mut pane, Rect::new(0, 0, 20, 12));
    assert_eq!(bars.len(), 1);
    let rows: Vec<&str> = screen.lines().collect();
    assert!(
        rows.iter()
            .any(|row| row.starts_with("abcdefghijklmnopqrs")),
        "{screen}"
    );
    assert!(rows.iter().any(|row| row.starts_with("t ")), "{screen}");
}

#[test]
fn message_headers_wrap_at_word_breaks() {
    let rows: Vec<String> = wrap_styled_line(&Line::raw("hello world"), 10)
        .into_iter()
        .map(|line| line.to_string())
        .collect();
    assert_eq!(rows, ["hello ", "world"]);
    let rows: Vec<String> = wrap_styled_line(&Line::raw("abcdefghijkl"), 5)
        .into_iter()
        .map(|line| line.to_string())
        .collect();
    assert_eq!(rows, ["abcde", "fghij", "kl"]);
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
    ctrl_enter(&mut p);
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
fn compose_attachments_add_several_files_once_and_still_take_one_typed_path() {
    let dir = tempfile::tempdir().unwrap();
    let one = dir.path().join("one.txt");
    let two = dir.path().join("two.txt");
    std::fs::write(&one, "one").unwrap();
    std::fs::write(&two, "two").unwrap();
    let mut compose = Compose {
        id: 1,
        account: 0,
        form: Form {
            fields: vec![FormField::text(ATTACHMENTS, Field::paths(""))],
            focus: 0,
        },
        attachments: Vec::new(),
        inline_attachments: Vec::new(),
        sending: false,
        saving_draft: false,
        in_reply_to: None,
        references: Vec::new(),
        back: None,
        draft_uid: None,
    };
    assert!(add_compose_attachments(
        &mut compose,
        vec![
            one.to_string_lossy().into_owned(),
            two.to_string_lossy().into_owned(),
            one.to_string_lossy().into_owned(),
        ],
    )
    .is_none());
    let one = std::fs::canonicalize(one).unwrap();
    let two = std::fs::canonicalize(two).unwrap();
    assert_eq!(compose.attachments, [one.clone(), two.clone()]);
    assert_eq!(compose.form.fields[0].note, "one.txt, two.txt");

    compose.form.set(ATTACHMENTS, &one.to_string_lossy());
    let typed = compose.form.get(ATTACHMENTS).to_string();
    assert!(add_compose_attachments(&mut compose, vec![typed]).is_none());
    assert_eq!(compose.attachments, [one, two]);
    assert!(add_compose_attachments(
        &mut compose,
        vec![dir.path().to_string_lossy().into_owned()]
    )
    .is_some());
}

#[test]
fn enter_on_an_attachment_folder_navigates_without_clearing_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("folder");
    std::fs::create_dir(&folder).unwrap();
    let mut field = Field::paths("");
    field.suggestions.values(
        "",
        [robotou_core::suggest::Candidate {
            value: folder.to_string_lossy().into_owned(),
            label: "folder/".into(),
            folder: true,
        }],
    );
    let compose = Compose {
        id: 1,
        account: 0,
        form: Form {
            fields: vec![FormField::text(ATTACHMENTS, field)],
            focus: 0,
        },
        attachments: Vec::new(),
        inline_attachments: Vec::new(),
        sending: false,
        saving_draft: false,
        in_reply_to: None,
        references: Vec::new(),
        back: None,
        draft_uid: None,
    };
    let vault = Vault::create(&dir.path().join("vault"), "long passphrase", Cost::MIN).unwrap();
    let mut pane = MailPane::new();
    pane.state = State::Open(Box::new(Open {
        vault,
        boxes: Vec::new(),
        current: 0,
        view: View::Compose(Box::new(compose)),
        confirm: None,
        bulks: std::collections::HashMap::new(),
        next_bulk: 1,
        next_compose_id: 2,
        pending_draft_saves: std::collections::VecDeque::new(),
        agent: MailAgentPanel::new(Vec::new(), None),
    }));

    press(&mut pane, KeyCode::Down);
    press(&mut pane, KeyCode::Enter);
    let State::Open(open) = &pane.state else {
        panic!()
    };
    let View::Compose(compose) = &open.view else {
        panic!()
    };
    assert_eq!(compose.form.get(ATTACHMENTS), folder.to_string_lossy());
    assert!(compose.attachments.is_empty());
}

#[test]
fn an_attachment_read_error_is_translated_at_the_ui_boundary() {
    use robotou_core::i18n::{with_lang, Lang};

    let missing = PathBuf::from("missing-attachment.txt");
    let draft = Draft {
        to: "a@example.com".into(),
        attachments: vec![missing.clone()],
        ..Draft::default()
    };
    let error = MailError::Compose(draft.build("", "me@example.com").unwrap_err());
    let shown = with_lang(Lang::Ja, || send_error(&error));
    assert!(
        shown.contains(&missing.to_string_lossy().into_owned()),
        "{shown}"
    );
    assert!(shown.contains("添付できません"), "{shown}");
    assert!(!shown.contains("cannot attach"), "{shown}");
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
    ctrl_enter(&mut p);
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
    ctrl_enter(&mut p);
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
    assert_eq!(tab.toolbar().len(), 1); // Web Mail is available for an unlocked account.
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
        assert_eq!(p.toolbar().len(), 1 + usize::from(has_page));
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

#[test]
fn compose_suggestions_keep_navigation_and_take_escape_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = opened(dir.path());
    let reading = Reading {
        account: 0,
        folder: String::new(),
        uid_validity: 0,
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
        layout: ReadingLayout::default(),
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
        uid_validity: 0,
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
        layout: ReadingLayout::default(),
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
fn agent_panel_split_toggle_and_focus() {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    let draw = |pane: &mut MailPane, height| {
        let area = Rect::new(0, 0, 80, height);
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, true, &mut Vec::new());
        (0..height)
            .map(|row| {
                (0..80)
                    .map(|column| buf[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    assert!(draw(&mut pane, 24).contains("Mail Agent"));
    assert!(!draw(&mut pane, 10).contains("Mail Agent"));
    ctrl(&mut pane, 'g');
    assert!(!draw(&mut pane, 24).contains("Mail Agent"));
    ctrl(&mut pane, 'g');
    ctrl(&mut pane, 'j');
    assert!(pane.open_mut().unwrap().agent.focused);
    press(&mut pane, KeyCode::Esc);
    assert!(!pane.open_mut().unwrap().agent.focused);
    pane.lock();
    assert!(!matches!(pane.state, State::Open(_)));
}

#[test]
fn tui_search_threading_drafts_and_folder_management() {
    let (mut pane, log) = marked_mail_pane();
    {
        let mailbox = &mut pane.open_mut().unwrap().boxes[0];
        mailbox.folders.push(Folder {
            name: "Drafts".into(),
            shown: "Drafts".into(),
            role: Some(Role::Drafts),
        });
        mailbox.messages[0].subject = "Re: conversation".into();
        mailbox.messages[0].in_reply_to = Some("root@example.com".into());
        mailbox.messages[1].subject = "conversation".into();
        mailbox.messages[1].message_id = Some("root@example.com".into());
    }

    press(&mut pane, KeyCode::Char('T'));
    assert!(pane.open_mut().unwrap().boxes[0].threaded);
    assert!(text(&pane).contains("conversation (2)"));
    press(&mut pane, KeyCode::Char('T'));

    press(&mut pane, KeyCode::Char('/'));
    typed(&mut pane, "conversation");
    press(&mut pane, KeyCode::Enter);
    assert!(pane.open_mut().unwrap().boxes[0].search_active);
    wait(&mut pane, "search command", |_| {
        log.lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("SEARCH"))
    });

    press(&mut pane, KeyCode::Char('c'));
    match &mut pane.open_mut().unwrap().view {
        View::Compose(compose) => {
            compose.form.set(TO, "a@example.com");
            compose.form.set(SUBJECT, "saved draft");
            compose.form.set(BODY, "body");
        }
        _ => panic!("not composing"),
    }
    ctrl(&mut pane, 's');
    assert!(text(&pane).contains("saving draft"));

    press(&mut pane, KeyCode::Esc);
    press(&mut pane, KeyCode::Char('y'));
    press(&mut pane, KeyCode::Char('F'));
    press(&mut pane, KeyCode::Char('n'));
    typed(&mut pane, "Projects");
    press(&mut pane, KeyCode::Enter);
    wait(&mut pane, "folder create", |_| {
        log.lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("CREATE"))
    });
}

struct TestAgentProvider {
    replies: std::sync::Mutex<std::collections::VecDeque<robotou_agent::testing::Reply>>,
}

impl TestAgentProvider {
    fn new(replies: Vec<robotou_agent::testing::Reply>) -> Arc<Self> {
        Arc::new(Self {
            replies: std::sync::Mutex::new(std::collections::VecDeque::from(replies)),
        })
    }
}

impl robotou_agent::Provider for TestAgentProvider {
    fn name(&self) -> &str {
        "test-mail-agent"
    }

    fn stream(
        &self,
        _req: &robotou_agent::ChatRequest,
        _cancel: &std::sync::atomic::AtomicBool,
        sink: &mut dyn FnMut(robotou_agent::StreamEvent),
    ) -> anyhow::Result<robotou_agent::Turn> {
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("no scripted reply left"))?;
        for step in reply.steps {
            match step {
                robotou_agent::testing::Step::Emit(ev) => sink(ev),
                robotou_agent::testing::Step::Fail(msg) => anyhow::bail!("{msg}"),
                robotou_agent::testing::Step::Wait(_) => {}
            }
        }
        Ok(reply.turn)
    }
}

struct TestAgentBackend {
    mutations: Arc<std::sync::Mutex<Vec<crate::mail_agent::MailMutation>>>,
}

impl crate::mail_agent::MailBackend for TestAgentBackend {
    fn list_accounts(&mut self) -> Result<Vec<crate::mail_agent::MailAccountInfo>, String> {
        Ok(vec![crate::mail_agent::MailAccountInfo {
            address: "me@example.com".into(),
            display_name: "Me".into(),
            active: true,
        }])
    }

    fn list_folders(
        &mut self,
        _account: &str,
    ) -> Result<Vec<crate::mail_agent::MailFolderInfo>, String> {
        Ok(vec![crate::mail_agent::MailFolderInfo {
            name: "INBOX".into(),
            shown: "INBOX".into(),
            role: Some("inbox".into()),
            unread: Some(0),
            total: Some(0),
        }])
    }

    fn list_messages(
        &mut self,
        account: &str,
        folder: &str,
        _limit: u32,
    ) -> Result<crate::mail_agent::MailListPage, String> {
        Ok(crate::mail_agent::MailListPage {
            account: account.into(),
            folder: folder.into(),
            uid_validity: 1,
            total: 0,
            messages: Vec::new(),
        })
    }

    fn search_messages(
        &mut self,
        account: &str,
        folder: &str,
        _filter: &robotou_mail::SearchFilter,
        _limit: u32,
    ) -> Result<crate::mail_agent::MailListPage, String> {
        Ok(crate::mail_agent::MailListPage {
            account: account.into(),
            folder: folder.into(),
            uid_validity: 1,
            total: 0,
            messages: Vec::new(),
        })
    }

    fn read_message(
        &mut self,
        _account: &str,
        _folder: &str,
        _uid: u32,
    ) -> Result<crate::mail_agent::MailMessageDetail, String> {
        Err("not found".into())
    }

    fn execute_mutation(
        &mut self,
        action: &crate::mail_agent::MailMutation,
    ) -> Result<String, String> {
        self.mutations.lock().unwrap().push(action.clone());
        Ok("ok".into())
    }
}

#[test]
fn agent_panel_chat_confirmation_approve_and_reject() {
    use robotou_agent::testing::{turn as make_turn, Reply as FakeReply};
    use robotou_agent::{Block, StopReason};

    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    let mutations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = TestAgentProvider::new(vec![
        FakeReply::turn(make_turn(
            vec![Block::ToolUse {
                id: "call_1".into(),
                name: "mail_create_folder".into(),
                input: serde_json::json!({ "name": "Archive2026" }),
            }],
            StopReason::ToolUse,
            None,
        )),
        FakeReply::text(&["Created Archive2026."]),
        FakeReply::turn(make_turn(
            vec![Block::ToolUse {
                id: "call_2".into(),
                name: "mail_delete_folder".into(),
                input: serde_json::json!({ "name": "Archive2026" }),
            }],
            StopReason::ToolUse,
            None,
        )),
        FakeReply::text(&["Okay, left Archive2026 intact."]),
    ]);
    let session = crate::mail_agent::MailAgentSession::with_provider(
        crate::mail_agent::MailAgentConfig::from_toml("").unwrap(),
        provider,
        Arc::new(std::sync::Mutex::new(TestAgentBackend {
            mutations: Arc::clone(&mutations),
        })),
    );
    pane.set_agent_session_for_test(session);

    let draw_24 = |pane: &mut MailPane| {
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, true, &mut Vec::new());
        (0..24)
            .map(|r| (0..80).map(|c| buf[(c, r)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    };

    ctrl(&mut pane, 'j');
    typed(&mut pane, "Create Archive2026");
    press(&mut pane, KeyCode::Enter);
    wait(
        &mut pane,
        "pending create confirmation",
        |p| matches!(&p.state, State::Open(o) if o.agent.session.pending_action().is_some()),
    );
    assert!(mutations.lock().unwrap().is_empty());
    let rendered = draw_24(&mut pane);
    assert!(rendered.contains("Approve"), "{rendered}");
    assert!(rendered.contains("Reject"), "{rendered}");

    press(&mut pane, KeyCode::Char('y'));
    wait(
        &mut pane,
        "approved turn finishes",
        |p| matches!(&p.state, State::Open(o) if !o.agent.session.is_busy()),
    );
    assert_eq!(mutations.lock().unwrap().len(), 1);
    assert!(draw_24(&mut pane).contains("Created Archive2026."));

    typed(&mut pane, "Delete Archive2026");
    press(&mut pane, KeyCode::Enter);
    wait(
        &mut pane,
        "pending delete confirmation",
        |p| matches!(&p.state, State::Open(o) if o.agent.session.pending_action().is_some()),
    );
    press(&mut pane, KeyCode::Char('n'));
    wait(
        &mut pane,
        "rejected turn finishes",
        |p| matches!(&p.state, State::Open(o) if !o.agent.session.is_busy()),
    );
    assert_eq!(
        mutations.lock().unwrap().len(),
        1,
        "rejected action must not execute"
    );
}

#[test]
fn agent_panel_ctrl_o_loads_draft_into_composer() {
    use robotou_agent::testing::{turn as make_turn, Reply as FakeReply};
    use robotou_agent::{Block, StopReason};

    let (mut pane, _log) = marked_mail_pane();
    let mutations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = TestAgentProvider::new(vec![
        FakeReply::turn(make_turn(
            vec![Block::ToolUse {
                id: "call_draft".into(),
                name: "mail_compose_draft".into(),
                input: serde_json::json!({
                    "to": "alice@example.com",
                    "subject": "Follow-up",
                    "body": "Hi Alice, thanks for the update."
                }),
            }],
            StopReason::ToolUse,
            None,
        )),
        FakeReply::text(&["Draft ready."]),
    ]);
    let session = crate::mail_agent::MailAgentSession::with_provider(
        crate::mail_agent::MailAgentConfig::from_toml("").unwrap(),
        provider,
        Arc::new(std::sync::Mutex::new(TestAgentBackend { mutations })),
    );
    pane.set_agent_session_for_test(session);

    ctrl(&mut pane, 'j');
    typed(&mut pane, "Draft reply to Alice");
    press(&mut pane, KeyCode::Enter);
    wait(&mut pane, "draft ready", |p| {
        matches!(
            &p.state,
            State::Open(o) if o.agent.last_draft().is_some() && !o.agent.session.is_busy()
        )
    });

    ctrl(&mut pane, 'o');
    let State::Open(open) = &pane.state else {
        panic!("mail is not open");
    };
    let View::Compose(compose) = &open.view else {
        panic!("Ctrl+O should open composer with Agent draft");
    };
    assert_eq!(compose.form.get(TO), "alice@example.com");
    assert_eq!(compose.form.get(SUBJECT), "Follow-up");
    assert_eq!(compose.form.get(BODY), "Hi Alice, thanks for the update.");
}

#[test]
fn agent_panel_approval_renders_all_preview_lines_and_scrolls_while_pending() {
    use robotou_agent::testing::{turn as make_turn, Reply as FakeReply};
    use robotou_agent::{Block, StopReason};

    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    let mutations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = TestAgentProvider::new(vec![
        FakeReply::turn(make_turn(
            vec![Block::ToolUse {
                id: "call_send".into(),
                name: "mail_send_message".into(),
                input: serde_json::json!({
                    "to": "alice@example.com",
                    "cc": "carol@example.com",
                    "bcc": "secret-audit@example.com",
                    "subject": "Quarterly Numbers",
                    "body": "Line 1 of body\nLine 2 of body\nLine 3 of body\nLine 4 of body"
                }),
            }],
            StopReason::ToolUse,
            None,
        )),
        FakeReply::text(&["Cancelled."]),
    ]);
    let session = crate::mail_agent::MailAgentSession::with_provider(
        crate::mail_agent::MailAgentConfig::from_toml("").unwrap(),
        provider,
        Arc::new(std::sync::Mutex::new(TestAgentBackend {
            mutations: Arc::clone(&mutations),
        })),
    );
    pane.set_agent_session_for_test(session);

    let draw_small = |pane: &mut MailPane| {
        let area = Rect::new(0, 0, 80, 14);
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, true, &mut Vec::new());
        (0..14)
            .map(|r| (0..80).map(|c| buf[(c, r)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    };

    ctrl(&mut pane, 'j');
    typed(&mut pane, "Send quarterly report");
    press(&mut pane, KeyCode::Enter);
    wait(
        &mut pane,
        "pending send confirmation",
        |p| matches!(&p.state, State::Open(o) if o.agent.session.pending_action().is_some()),
    );

    // Collect every line visible across bottom + scrolled-up frames while confirmation is pending.
    let mut observed = draw_small(&mut pane);
    for _ in 0..12 {
        press(&mut pane, KeyCode::Up);
        observed.push('\n');
        observed.push_str(&draw_small(&mut pane));
    }
    // PageUp / PageDown also work while confirmation is pending.
    press(&mut pane, KeyCode::PageDown);
    observed.push('\n');
    observed.push_str(&draw_small(&mut pane));
    press(&mut pane, KeyCode::PageUp);
    observed.push('\n');
    observed.push_str(&draw_small(&mut pane));

    assert!(observed.contains("[HIGH]"), "{observed}");
    assert!(observed.contains("To: alice@example.com"), "{observed}");
    assert!(observed.contains("Cc: carol@example.com"), "{observed}");
    assert!(
        observed.contains("Bcc: secret-audit@example.com"),
        "{observed}"
    );
    assert!(
        observed.contains("Subject: Quarterly Numbers"),
        "{observed}"
    );
    assert!(observed.contains("Line 1 of body"), "{observed}");
    assert!(observed.contains("Line 4 of body"), "{observed}");
    assert!(
        observed.contains("WARNING: Sending an email cannot be undone."),
        "{observed}"
    );

    // Confirmation is still pending until user explicitly approves or rejects.
    assert!(matches!(
        &pane.state,
        State::Open(o) if o.agent.session.pending_action().is_some()
    ));
    press(&mut pane, KeyCode::Char('n'));
    wait(
        &mut pane,
        "rejected turn finishes",
        |p| matches!(&p.state, State::Open(o) if !o.agent.session.is_busy()),
    );
    assert!(mutations.lock().unwrap().is_empty());
}

fn opened_with_account(dir: &std::path::Path, imap: Server) -> MailPane {
    let mut pane = opened(dir);
    let account = Account {
        address: "me@example.com".into(),
        display_name: "Me".into(),
        login: "me@example.com".into(),
        imap,
        smtp: Server::new("127.0.0.1", 9, Security::Plain),
        auth: Auth::Password {
            password: Zeroizing::new("pw".into()),
        },
    };
    pane.add_account(account);
    pane
}

#[test]
fn editing_draft_in_tui_preserves_bcc_and_existing_attachments() {
    use robotou_mail::testing::{stateful_imap, MockImapState};
    use robotou_mail::AttachmentData;

    let mut initial = MockImapState::default();
    let draft_raw = Draft {
        to: "alice@example.com".into(),
        cc: "bob@example.com".into(),
        bcc: "hidden@example.com".into(),
        subject: "Draft With Attachment".into(),
        body: "Initial draft body".into(),
        inline_attachments: vec![AttachmentData {
            name: "spec.pdf".into(),
            mime: "application/pdf".into(),
            bytes: b"%PDF-1.4\n".to_vec(),
        }],
        ..Draft::default()
    }
    .build_draft("Me", "me@example.com")
    .unwrap();
    initial
        .folder_mut("Drafts")
        .unwrap()
        .push(&["\\Draft", "\\Seen"], draft_raw);

    let (imap, state, _) = stateful_imap(initial);
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened_with_account(dir.path(), imap);
    wait(
        &mut pane,
        "folders",
        |p| matches!(&p.state, State::Open(o) if o.boxes[0].folders.len() >= 4),
    );

    // Switch to Drafts and open the draft.
    if let State::Open(open) = &mut pane.state {
        open.boxes[0].go_to("Drafts");
    }
    wait(
        &mut pane,
        "drafts list",
        |p| matches!(&p.state, State::Open(o) if o.boxes[0].messages.len() == 1),
    );
    press(&mut pane, KeyCode::Enter);
    wait(
        &mut pane,
        "reading draft",
        |p| matches!(&p.state, State::Open(o) if matches!(o.view, View::Read(_))),
    );

    // Press 'e' to edit the draft -> Bcc and existing attachment bytes must be preserved!
    press(&mut pane, KeyCode::Char('e'));
    let State::Open(open) = &pane.state else {
        panic!("mail not open");
    };
    let View::Compose(compose) = &open.view else {
        panic!("pressing e in Drafts should open composer");
    };
    assert_eq!(compose.form.get(TO), "alice@example.com");
    assert_eq!(compose.form.get(CC), "bob@example.com");
    assert_eq!(compose.form.get(BCC), "hidden@example.com");
    assert_eq!(compose.inline_attachments.len(), 1);
    assert_eq!(compose.inline_attachments[0].name, "spec.pdf");
    assert_eq!(compose.inline_attachments[0].mime, "application/pdf");
    assert_eq!(compose.inline_attachments[0].bytes, b"%PDF-1.4\n");

    // Re-save the draft via Ctrl+S -> replaced draft in Drafts still keeps Bcc and attachment!
    ctrl(&mut pane, 's');
    wait(&mut pane, "draft resaved", |p| {
        matches!(
            &p.state,
            State::Open(o) if matches!(&o.view, View::Compose(c) if c.draft_uid == Some((2, 2)))
        )
    });
    let st = state.lock().unwrap();
    let drafts = st.folder("Drafts").unwrap();
    assert_eq!(drafts.messages.len(), 1);
    let saved_msg = robotou_mail::message::parse(&drafts.messages[0].raw);
    assert_eq!(saved_msg.bcc.len(), 1);
    assert_eq!(saved_msg.bcc[0].address, "hidden@example.com");
    assert_eq!(saved_msg.attachments.len(), 1);
    assert_eq!(saved_msg.attachments[0].name, "spec.pdf");
    assert_eq!(
        robotou_mail::message::attachment(&drafts.messages[0].raw, 0).unwrap(),
        b"%PDF-1.4\n"
    );
}

#[test]
fn tui_search_preserves_server_body_matches_and_draft_save_uses_drafts_uid_validity() {
    use robotou_mail::testing::{stateful_imap, MockImapState};

    let mut initial = MockImapState::default();
    initial.folder_mut("INBOX").unwrap().push(
        &[],
        b"From: Alice <alice@example.com>\r\nSubject: Generic\r\n\r\nHidden body needle xyz123\r\n"
            .to_vec(),
    );
    let (imap, state, _) = stateful_imap(initial);
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened_with_account(dir.path(), imap);
    wait(
        &mut pane,
        "inbox list",
        |p| matches!(&p.state, State::Open(o) if o.boxes[0].messages.len() == 1 && o.boxes[0].uid_validity == 1),
    );

    // 1. Server-side search matching body-only needle must NOT be stripped by matches_summary!
    if let State::Open(open) = &mut pane.state {
        open.boxes[0].search_filter.query = "xyz123".into();
        open.boxes[0].run_search();
    }
    wait(
        &mut pane,
        "search completes",
        |p| matches!(&p.state, State::Open(o) if !o.boxes[0].loading && o.boxes[0].search_active),
    );
    if let State::Open(open) = &pane.state {
        assert_eq!(
            open.boxes[0].messages.len(),
            1,
            "body-only search match must not be filtered out by matches_summary"
        );
        assert_eq!(open.boxes[0].messages[0].subject, "Generic");
    }

    // 2. While still viewing INBOX (uid_validity = 1), compose and save a draft twice:
    // Drafts has uid_validity = 2, so Reply::DraftSaved must bind (2, uid) instead of (1, uid)!
    pane.compose(
        0,
        Draft {
            to: "bob@example.com".into(),
            subject: "WIP".into(),
            body: "v1".into(),
            ..Draft::default()
        },
        None,
    );
    ctrl(&mut pane, 's');
    wait(&mut pane, "first draft saved", |p| {
        matches!(
            &p.state,
            State::Open(o) if matches!(&o.view, View::Compose(c) if c.draft_uid == Some((2, 1)))
        )
    });
    // Saving a second time replaces UID 1 under Drafts' uid_validity = 2 cleanly without duplicates.
    ctrl(&mut pane, 's');
    wait(&mut pane, "second draft saved", |p| {
        matches!(
            &p.state,
            State::Open(o) if matches!(&o.view, View::Compose(c) if c.draft_uid == Some((2, 2)))
        )
    });
    assert_eq!(
        state
            .lock()
            .unwrap()
            .folder("Drafts")
            .unwrap()
            .messages
            .len(),
        1,
        "repeated draft save must replace previous draft using Drafts uid_validity"
    );
}

#[test]
fn open_web_mail_never_reuses_locked_or_stopped_server() {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    pane.detect_gui = || true;
    pane.launch_web = |_| crate::mail_web::LaunchMode::AppWindow("test-browser".into());

    assert!(pane.open_web_mail());
    let first_port = pane.web_server.as_ref().unwrap().port();
    let first_token = pane.web_server.as_ref().unwrap().token().to_string();

    // Simulate the user locking the session inside the Web Mail window.
    pane.web_server
        .as_ref()
        .unwrap()
        .state()
        .lock()
        .unwrap()
        .lock();
    assert!(pane.web_server.as_ref().unwrap().is_locked());
    assert!(!pane.web_server.as_ref().unwrap().is_running());

    // Reopening Web Mail must NOT reuse the locked/stopped server; it starts a fresh one!
    assert!(pane.open_web_mail());
    let second = pane.web_server.as_ref().unwrap();
    assert!(second.is_running());
    assert!(!second.is_locked());
    assert_ne!(second.token(), first_token);
    assert!(second.port() != first_port || second.token() != first_token);
}

#[test]
fn account_renewed_callback_persists_refreshed_oauth_tokens_to_vault() {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    let original = Account {
        address: "oauth@example.com".into(),
        display_name: "OAuth User".into(),
        login: "oauth@example.com".into(),
        imap: Server::new("127.0.0.1", 9, Security::Plain),
        smtp: Server::new("127.0.0.1", 9, Security::Plain),
        auth: Auth::OAuth2 {
            provider: Provider::Microsoft,
            client_id: "cid".into(),
            client_secret: None,
            refresh_token: Zeroizing::new("old-refresh".into()),
            access_token: Zeroizing::new("old-access".into()),
            expires_at: 100,
        },
    };
    pane.add_account(original.clone());

    let cb = pane.account_renewed_callback();
    let mut rotated = original;
    rotated.auth = Auth::OAuth2 {
        provider: Provider::Microsoft,
        client_id: "cid".into(),
        client_secret: None,
        refresh_token: Zeroizing::new("new-rotated-refresh".into()),
        access_token: Zeroizing::new("new-access".into()),
        expires_at: 9_999_999,
    };
    cb(rotated);

    assert!(pane.tick());

    // Reopen vault from disk and verify the rotated refresh token was persisted!
    let reopened = Vault::open(&dir.path().join("mail/accounts.json"), "long passphrase").unwrap();
    let saved = reopened
        .accounts
        .iter()
        .find(|a| a.address == "oauth@example.com")
        .unwrap();
    match &saved.auth {
        Auth::OAuth2 {
            refresh_token,
            access_token,
            expires_at,
            ..
        } => {
            assert_eq!(refresh_token.as_str(), "new-rotated-refresh");
            assert_eq!(access_token.as_str(), "new-access");
            assert_eq!(*expires_at, 9_999_999);
        }
        other => panic!("expected OAuth2 auth, got {other:?}"),
    }
}

#[test]
fn delayed_draft_save_reply_never_binds_to_a_newer_composer() {
    let (mut pane, _log) = marked_mail_pane();
    // Open Draft A and start saving it (sets saving_draft = true and queues compose_id A).
    pane.compose(
        0,
        Draft {
            to: "a@example.com".into(),
            subject: "Draft A".into(),
            ..Draft::default()
        },
        None,
    );
    pane.save_draft();
    assert_eq!(pane.open_mut().unwrap().pending_draft_saves.len(), 1);
    // Repeated Ctrl+S while in-flight is serialized (ignored until reply arrives).
    pane.save_draft();
    assert_eq!(pane.open_mut().unwrap().pending_draft_saves.len(), 1);

    // User discards Draft A and opens a brand new Draft B before Draft A's reply returns.
    pane.compose(
        0,
        Draft {
            to: "b@example.com".into(),
            subject: "Draft B".into(),
            ..Draft::default()
        },
        None,
    );

    // Delayed DraftSaved reply for Draft A arrives.
    pane.take_reply(
        0,
        robotou_mail::worker::Reply::DraftSaved {
            folder: "Drafts".into(),
            uid_validity: Some(42),
            uid: Some(99),
        },
    );

    let View::Compose(compose_b) = &pane.open_mut().unwrap().view else {
        panic!("expected Draft B composer");
    };
    assert_eq!(compose_b.form.get(SUBJECT), "Draft B");
    assert_eq!(
        compose_b.draft_uid, None,
        "Draft A's delayed UID must not bind to Draft B"
    );
}

#[test]
fn agent_panel_wraps_wide_cjk_preview_by_display_cell_width() {
    let sample = "发送给：张三 <zhangsan@example.com> 抄送：李四，主题：季度安全审计确认";
    let wrapped = agent_panel::wrap(sample, 16);
    assert!(wrapped.len() >= 4, "expected CJK wrapping: {wrapped:?}");
    for line in &wrapped {
        assert!(
            line.width() <= 16,
            "line exceeded terminal cell width 16: {:?} (width {})",
            line,
            line.width()
        );
    }
    assert_eq!(wrapped.concat(), sample);
}

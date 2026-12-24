use std::io::Write as _;
use std::net::TcpStream;
use std::sync::OnceLock;

use robotou_mail::testing::{
    fake_imap, fake_imap_server, fake_smtp, fake_smtp_server, fake_token_server, FakeImapServer,
    FakeSmtpServer,
};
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

fn wait_for_folders(worker: &robotou_mail::Worker, context: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .unwrap_or_default();
        assert!(
            !remaining.is_zero(),
            "{context}: Folders reply did not arrive before the failure deadline"
        );
        match worker.recv_timeout(remaining) {
            Ok(Reply::Folders(_)) => return,
            Ok(Reply::Failed { request, error }) => {
                panic!("{context}: worker failed {request:?}: {error}")
            }
            Ok(other) => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{context}: received unrelated replies until the failure deadline; last: {other:?}"
                );
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("{context}: Folders reply timed out")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("{context}: worker disconnected before the Folders reply")
            }
        }
    }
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

fn marked_mail_pane() -> (MailPane, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    marked_mail_pane_with(false)
}

fn marked_mail_pane_with(
    fail_unread: bool,
) -> (MailPane, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    marked_mail_pane_server(fail_unread, 9)
}

thread_local! {
    /// libtest runs each test on its own thread, so these are removed when the test ends,
    /// whether it passed or panicked.
    static TEST_DIRS: std::cell::RefCell<Vec<tempfile::TempDir>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A bare path owned by the current test thread, for helpers that hand it to a pane.
fn test_dir() -> std::path::PathBuf {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    TEST_DIRS.with(|dirs| dirs.borrow_mut().push(dir));
    path
}

fn marked_mail_pane_server(
    fail_unread: bool,
    server_validity: u32,
) -> (MailPane, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let dir = test_dir();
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
    let mut pane = opened(&dir);
    // This legacy helper historically dropped its TempDir here; preserve that setup while the
    // test-thread root removes any files the pane subsequently recreates.
    std::fs::remove_dir_all(&dir).unwrap();
    let open = pane.open_mut().unwrap();
    open.vault.accounts.push(account.clone());
    let mut box_ = Mailbox::open_on(account, "INBOX", false, false);
    box_.uid_validity = 9;
    box_.total = 3;
    box_.folders = vec![
        Folder {
            name: "INBOX".into(),
            shown: "INBOX".into(),
            delimiter: Some("/".into()),
            special_use: false,
            role: Some(Role::Inbox),
        },
        Folder {
            name: "Archive".into(),
            shown: "Archive".into(),
            delimiter: Some("/".into()),
            special_use: false,
            role: Some(Role::Archive),
        },
        Folder {
            name: "Trash".into(),
            shown: "Trash".into(),
            delimiter: Some("/".into()),
            special_use: false,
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
            preview: message::MessagePreview::available(format!(
                "Real preview body {uid} with 中文 cells"
            )),
            ..Summary::default()
        })
        .collect();
    open.boxes.push(box_);
    (pane, log)
}

/// Owned counterpart used by Pass 00 characterization tests. The legacy tuple helpers above are
/// retained for older tests, but these guards keep both fixture runtimes and the temporary vault
/// alive until the pane and its workers have been dropped.
fn marked_mail_pane_owned() -> (
    MailPane,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    FakeImapServer,
    FakeSmtpServer,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let imap_fixture = fake_imap_server(|command| {
        if command.starts_with("SELECT") {
            vec!["* 3 EXISTS".into(), "* OK [UIDVALIDITY 9] ok".into()]
        } else if command.starts_with("CAPABILITY") {
            vec!["* CAPABILITY IMAP4rev1 MOVE".into()]
        } else if command.starts_with("UID FETCH ") {
            let uid = command
                .split_whitespace()
                .nth(2)
                .unwrap()
                .parse::<u32>()
                .unwrap();
            let raw = format!(
                "From: sender{uid}@example.test\r\nSubject: message {uid}\r\n\r\nbody {uid}\r\n"
            );
            vec![format!(
                "* {uid} FETCH (UID {uid} FLAGS () BODY[] {{{}}}\r\n{})",
                raw.len(),
                raw
            )]
        } else {
            Vec::new()
        }
    });
    let smtp_fixture = fake_smtp_server("PLAIN", true);
    let log = imap_fixture.log();
    let account = Account {
        address: "me@example.com".into(),
        display_name: String::new(),
        login: "me@example.com".into(),
        imap: imap_fixture.server(),
        smtp: smtp_fixture.server(),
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
            delimiter: Some("/".into()),
            special_use: false,
            role: Some(Role::Inbox),
        },
        Folder {
            name: "Archive".into(),
            shown: "Archive".into(),
            delimiter: Some("/".into()),
            special_use: false,
            role: Some(Role::Archive),
        },
        Folder {
            name: "Trash".into(),
            shown: "Trash".into(),
            delimiter: Some("/".into()),
            special_use: false,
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
            preview: message::MessagePreview::available(format!(
                "Real preview body {uid} with 中文 cells"
            )),
            ..Summary::default()
        })
        .collect();
    open.boxes.push(box_);
    (pane, log, imap_fixture, smtp_fixture, dir)
}

/// A pane with a new, open vault in `dir`.
pub(super) fn opened(dir: &std::path::Path) -> MailPane {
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
        robotou_core::list::mouse_at(MouseEventKind::Down(MouseButton::Left), first as u16);
    click.modifiers = KeyModifiers::CONTROL;
    pane.handle_mouse(click, &mut Ctx::new());
    assert_eq!(pane.open_mut().unwrap().boxes[0].marks.len(), 2);
    pane.handle_mouse(
        robotou_core::list::click_at((first + 1) as u16),
        &mut Ctx::new(),
    );
    assert!(pane.open_mut().unwrap().boxes[0].marks.is_empty());
}

#[test]
fn right_click_keeps_marked_messages_and_double_delete_confirms_only_once() {
    let (mut pane, log) = marked_mail_pane();
    draw_reading(&mut pane, Rect::new(7, 4, 60, 16));
    let at = pane.whole_layout.list_hits[0].0;
    let click = |button| MouseEvent {
        kind: MouseEventKind::Down(button),
        column: at.x,
        row: at.y,
        modifiers: KeyModifiers::NONE,
    };
    let mut ctx = Ctx::new();
    pane.handle_mouse(click(MouseButton::Left), &mut ctx);
    assert_eq!(pane.open_mut().unwrap().boxes[0].marks.len(), 1);
    assert!(pane.run_command("mail.select_all", &[], &mut ctx));
    pane.handle_mouse(click(MouseButton::Right), &mut ctx);
    assert_eq!(pane.open_mut().unwrap().boxes[0].marks.len(), 3);
    assert!(pane.run_command("mail.delete", &[], &mut ctx));
    assert!(text(&pane).contains("Delete 3 marked messages?"));
    press(&mut pane, KeyCode::Esc);
    assert!(pane.open_mut().unwrap().confirm.is_none());
    press(&mut pane, KeyCode::Delete);
    let mut held = key(KeyCode::Delete);
    held.kind = KeyEventKind::Repeat;
    pane.handle_key(held, &mut ctx);
    assert!(pane.open_mut().unwrap().confirm.is_some());
    press(&mut pane, KeyCode::Delete);
    assert!(pane.open_mut().unwrap().confirm.is_none());
    wait(&mut pane, "double Delete", |p| {
        text(p).contains("3 done, 0 not done")
    });
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|line| line.starts_with("UID MOVE"))
            .count(),
        1
    );
}

#[test]
fn message_menus_follow_the_focused_region_and_selection() {
    let (mut pane, _) = marked_mail_pane();
    let commands = |p: &MailPane| {
        let (main, more) = p.context_menu_groups();
        let ids = |items: Vec<robotou_core::MenuItem>| {
            items
                .into_iter()
                .map(|i| i.command.as_str().to_owned())
                .collect::<Vec<_>>()
        };
        (ids(main), ids(more))
    };
    assert_eq!(press(&mut pane, KeyCode::Char('m')), Handled::No);
    let (single, more) = commands(&pane);
    assert_eq!(
        single,
        [
            "mail.read",
            "mail.reply",
            "mail.forward",
            "mail.toggle_seen",
            "mail.toggle_star",
            "mail.move",
            "mail.delete"
        ]
    );
    for cmd in [
        "mail.categories",
        "mail.reply_all",
        "mail.select_all",
        "mail.export 1",
        "mail.contacts",
    ] {
        assert!(more.iter().any(|item| item == cmd), "{cmd}");
    }
    ctrl(&mut pane, 'a');
    let (batch, more) = commands(&pane);
    assert_eq!(
        batch,
        [
            "mail.toggle_seen",
            "mail.move",
            "mail.export 3",
            "mail.delete"
        ]
    );
    assert!(!more.iter().any(|cmd| matches!(
        cmd.as_str(),
        "mail.reply" | "mail.reply_all" | "mail.toggle_star"
    )));
    assert!(!pane.run_command("mail.reply", &[], &mut Ctx::new()));
    assert!(pane
        .context_menu_groups()
        .0
        .last()
        .unwrap()
        .label
        .contains('3'));

    let mut reader = MailPane::reading_for_test("text".into());
    let (main, more) = commands(&reader);
    assert_eq!(
        main,
        [
            "mail.reply",
            "mail.reply_all",
            "mail.forward",
            "mail.export 1",
            "mail.delete"
        ]
    );
    assert!(more.iter().any(|cmd| cmd == "mail.categories"));
    reader.region = MailRegion::List;
    assert_eq!(commands(&reader).0, single);
}

#[test]
fn context_export_reads_selected_messages_without_marking_read() {
    let (mut pane, log, _imap, _smtp, dir) = marked_mail_pane_owned();
    pane.open_mut().unwrap().vault.save().unwrap();
    let mut ctx = Ctx::new();
    for _ in 0..2 {
        press(&mut pane, KeyCode::Char(' '));
    }
    assert!(pane
        .context_menu()
        .iter()
        .any(|i| i.command.as_str() == "mail.export 2"));
    assert!(pane.run_command("mail.export", &["2".into()], &mut ctx));
    assert!(!pane.run_command("mail.export", &["2".into()], &mut ctx));
    wait(&mut pane, "mbox export", |p| p.export.is_none());
    let out = dir.path().join("mail/exports");
    let find = |ext: &str| {
        std::fs::read_dir(&out)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == ext))
    };
    let mbox =
        std::fs::read_to_string(find("mbox").unwrap_or_else(|| panic!("{}", text(&pane)))).unwrap();
    assert!(mbox.contains("body 3") && mbox.contains("body 2") && !mbox.contains("body 1"));
    assert_eq!(mbox.matches("From robotou@localhost").count(), 2);
    assert_eq!(pane.open_mut().unwrap().boxes[0].marks.len(), 2);
    press(&mut pane, KeyCode::Esc);
    assert!(pane.run_command("mail.export", &["1".into()], &mut ctx));
    wait(&mut pane, "eml export", |p| p.export.is_none());
    let raw = std::fs::read_to_string(find("eml").unwrap()).unwrap();
    assert!(raw.starts_with("From: sender1") && raw.ends_with("body 1\r\n"));
    assert!(log
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.starts_with("UID FETCH "))
        .all(|s| s.contains("PEEK")));
}

#[test]
fn marked_mail_actions_use_one_uid_set_and_one_question() {
    let (mut pane, log) = marked_mail_pane();
    ctrl(&mut pane, 'a');
    press(&mut pane, KeyCode::Delete);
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
    let (rendered, _) = draw_reading(&mut pane, Rect::new(7, 4, 60, 16));
    assert!(rendered.contains("3 done, 0 not done"), "{rendered}");
}

#[test]
fn marked_read_and_move_are_batched_by_uid_set() {
    let (mut pane, log) = marked_mail_pane();
    ctrl(&mut pane, 'a');
    assert!(pane.run_command("mail.toggle_seen", &[], &mut Ctx::new()));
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
    assert!(pane.run_command("mail.move", &[], &mut Ctx::new()));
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
    assert!(pane.run_command("mail.toggle_seen", &[], &mut Ctx::new()));
    wait(&mut pane, "the partial flag result", |pane| {
        text(pane).contains("2 done, 1 not done")
    });
    let b = &pane.open_mut().unwrap().boxes[0];
    assert_eq!(b.marks.len(), 1);
    assert!(b.marks.contains(&b.key(1)));
    assert!(text(&pane).contains("refused unread"));
    let (rendered, _) = draw_reading(&mut pane, Rect::new(7, 4, 60, 16));
    assert!(rendered.contains("refused unread"), "{rendered}");
}

#[test]
fn an_older_single_reply_does_not_complete_a_new_batch() {
    let (mut pane, _) = marked_mail_pane_with(true);
    pane.open_mut().unwrap().boxes[0].cursor.selected = 2;

    assert!(pane.run_command("mail.toggle_star", &[], &mut Ctx::new()));
    press(&mut pane, KeyCode::Char(' '));
    assert!(pane.run_command("mail.toggle_seen", &[], &mut Ctx::new()));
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
    assert!(pane.run_command("mail.toggle_seen", &[], &mut Ctx::new()));
    {
        let b = &mut pane.open_mut().unwrap().boxes[0];
        b.marks.set([b.key(2)], None);
    }
    assert!(pane.run_command("mail.toggle_seen", &[], &mut Ctx::new()));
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
fn unknown_bulk_reply_keeps_batch_until_other_account_success_settles() {
    let (mut pane, _) = marked_mail_pane();
    let mut second_account = pane.open_mut().unwrap().vault.accounts[0].clone();
    second_account.address = "other@example.com".into();
    second_account.login = "other@example.com".into();
    let mut second = Mailbox::open_on(second_account.clone(), "INBOX", false, false);
    second.uid_validity = 9;
    second.total = 1;
    second.messages = vec![Summary {
        uid: 8,
        subject: "other account message".into(),
        ..Summary::default()
    }];
    second.marks.set([second.key(8)], None);
    let open = pane.open_mut().unwrap();
    open.vault.accounts.push(second_account);
    open.boxes.push(second);
    open.bulks.insert(
        77,
        BulkResult {
            pending: 2,
            pending_actions: vec![
                (0, "delete messages".into(), "me@example.com".into()),
                (1, "delete messages".into(), "other@example.com".into()),
            ],
            ..BulkResult::default()
        },
    );
    let first = Request::Delete {
        batch: Some(77),
        folder: "INBOX".into(),
        uid_validity: 9,
        uids: vec![3],
        trash: Some("Trash".into()),
    };
    pane.take_reply(
        0,
        Reply::Failed {
            request: first,
            error: MailError::UnknownOutcome {
                operation: "delete messages",
                detail: "lost acknowledgement".into(),
            },
        },
    );
    assert!(pane.open_mut().unwrap().bulks.contains_key(&77));
    assert_eq!(
        pane.agent_outcomes.snapshot().last().unwrap().code,
        crate::agent::MutationOutcomeCode::Unknown
    );

    let second = Request::Delete {
        batch: Some(77),
        folder: "INBOX".into(),
        uid_validity: 9,
        uids: vec![8],
        trash: Some("Trash".into()),
    };
    pane.take_reply(1, Reply::Done(second));
    let open = pane.open_mut().unwrap();
    assert!(!open.bulks.contains_key(&77));
    assert!(open.boxes[1].messages.is_empty());
    assert!(open.boxes[1].marks.is_empty());
    assert!(text(&pane).contains("1 done, 0 not done, 1 unknown"));
}

#[test]
fn unknown_bulk_reply_last_keeps_three_count_summary() {
    let (mut pane, _) = marked_mail_pane();
    let mut second_account = pane.open_mut().unwrap().vault.accounts[0].clone();
    second_account.address = "other@example.com".into();
    second_account.login = "other@example.com".into();
    let mut second = Mailbox::open_on(second_account.clone(), "INBOX", false, false);
    second.uid_validity = 9;
    second.total = 1;
    second.messages = vec![Summary {
        uid: 8,
        subject: "other account message".into(),
        ..Summary::default()
    }];
    second.marks.set([second.key(8)], None);
    let open = pane.open_mut().unwrap();
    open.vault.accounts.push(second_account);
    open.boxes.push(second);
    open.bulks.insert(
        78,
        BulkResult {
            pending: 2,
            pending_actions: vec![
                (0, "delete messages".into(), "me@example.com".into()),
                (1, "delete messages".into(), "other@example.com".into()),
            ],
            ..BulkResult::default()
        },
    );
    pane.take_reply(
        1,
        Reply::Done(Request::Delete {
            batch: Some(78),
            folder: "INBOX".into(),
            uid_validity: 9,
            uids: vec![8],
            trash: Some("Trash".into()),
        }),
    );
    assert!(pane.open_mut().unwrap().bulks.contains_key(&78));
    pane.take_reply(
        0,
        Reply::Failed {
            request: Request::Delete {
                batch: Some(78),
                folder: "INBOX".into(),
                uid_validity: 9,
                uids: vec![3],
                trash: Some("Trash".into()),
            },
            error: MailError::UnknownOutcome {
                operation: "delete messages",
                detail: "lost acknowledgement".into(),
            },
        },
    );

    assert!(!pane.open_mut().unwrap().bulks.contains_key(&78));
    assert!(text(&pane).contains("1 done, 0 not done, 1 unknown"));
    assert!(!text(&pane).contains("The server may have completed this action"));
}

#[test]
fn a_changed_uidvalidity_refuses_the_whole_action() {
    let (mut pane, log) = marked_mail_pane_server(false, 10);
    press(&mut pane, KeyCode::Char(' '));
    press(&mut pane, KeyCode::Delete);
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
fn retained_reader_delete_uses_its_original_account_identity() {
    let (mut pane, first_log) = marked_mail_pane();
    let (imap, second_log) = fake_imap(|command| {
        if command.starts_with("SELECT") {
            vec!["* 1 EXISTS".into(), "* OK [UIDVALIDITY 9] ok".into()]
        } else if command.starts_with("CAPABILITY") {
            vec!["* CAPABILITY IMAP4rev1 MOVE".into()]
        } else {
            Vec::new()
        }
    });
    let (smtp, _) = fake_smtp("PLAIN", true);
    let second = Account {
        address: "other@example.com".into(),
        display_name: String::new(),
        login: "other@example.com".into(),
        imap,
        smtp,
        auth: Auth::Password {
            password: Zeroizing::new("pw".into()),
        },
    };
    let mut second_box = Mailbox::open_on(second.clone(), "INBOX", false, false);
    second_box.uid_validity = 9;
    second_box.total = 1;
    second_box.folders = pane.open_mut().unwrap().boxes[0].folders.clone();
    second_box.messages = vec![Summary {
        uid: 3,
        subject: "same numeric identity in another account".into(),
        ..Summary::default()
    }];
    {
        let open = pane.open_mut().unwrap();
        open.vault.accounts.push(second);
        open.boxes.push(second_box);
        open.view = View::Read(Box::new(Reading {
            account: 0,
            folder: "INBOX".into(),
            uid_validity: 9,
            uid: 3,
            raw: Vec::new(),
            message: Box::new(Message {
                subject: "account one reader".into(),
                text: "body".into(),
                ..Message::default()
            }),
            has_page: false,
            scroll: 0,
            layout: ReadingLayout::default(),
            save: None,
        }));
    }
    pane.region = MailRegion::List;
    draw_reading(&mut pane, Rect::new(0, 0, 120, 28));
    press(&mut pane, KeyCode::Tab);
    assert_eq!(pane.open_mut().unwrap().current, 1);
    pane.region = MailRegion::Content;
    press(&mut pane, KeyCode::Delete);
    assert!(
        text(&pane).contains("Delete this message from me@example.com?"),
        "{}",
        text(&pane)
    );
    press(&mut pane, KeyCode::Delete);
    wait(&mut pane, "original-account delete", |_| {
        first_log
            .lock()
            .unwrap()
            .iter()
            .any(|command| command.starts_with("UID MOVE 3"))
    });
    assert!(second_log
        .lock()
        .unwrap()
        .iter()
        .all(|command| !command.starts_with("UID MOVE") && !command.starts_with("UID STORE")));
}

#[test]
fn retained_reader_delete_fails_safely_when_account_disappears() {
    let (mut pane, log) = marked_mail_pane();
    pane.open_mut().unwrap().view = View::Read(Box::new(Reading {
        account: 0,
        folder: "INBOX".into(),
        uid_validity: 9,
        uid: 3,
        raw: Vec::new(),
        message: Box::new(Message::default()),
        has_page: false,
        scroll: 0,
        layout: ReadingLayout::default(),
        save: None,
    }));
    pane.region = MailRegion::Content;
    press(&mut pane, KeyCode::Delete);
    {
        let open = pane.open_mut().unwrap();
        open.vault.accounts.clear();
        open.boxes.clear();
    }
    press(&mut pane, KeyCode::Char('y'));
    assert!(text(&pane).contains("no longer in the mail vault"));
    assert!(log.lock().unwrap().iter().all(|command| {
        !command.starts_with("UID MOVE")
            && !command.starts_with("UID STORE")
            && !command.starts_with("EXPUNGE")
    }));
}

#[test]
fn a_delete_question_keeps_the_uidvalidity_it_was_asked_under() {
    let (mut pane, log) = marked_mail_pane_server(false, 10);
    press(&mut pane, KeyCode::Delete);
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
    press(&mut pane, KeyCode::Delete);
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
    let server = Server::new("127.0.0.1", 9, Security::Plain);
    let account = Account {
        address: "reader@example.com".into(),
        display_name: String::new(),
        login: "reader@example.com".into(),
        imap: server.clone(),
        smtp: server,
        auth: Auth::Password {
            password: Zeroizing::new("pw".into()),
        },
    };
    let open = pane.open_mut().unwrap();
    open.vault.accounts.push(account.clone());
    open.boxes
        .push(Mailbox::open_on(account, "INBOX", false, false));
    open.view = View::Read(Box::new(Reading {
        account: 0,
        folder: "INBOX".into(),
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
    pane.region = MailRegion::Content;
    (dir, pane)
}

fn draw_reading(pane: &mut MailPane, area: Rect) -> (String, Vec<robotou_core::ScrollbarRegion>) {
    let mut buf = Buffer::empty(area);
    let mut scrollbars = Vec::new();
    pane.render(area, &mut buf, true, &mut scrollbars);
    let text = (0..area.height)
        .map(|row| {
            (0..area.width)
                .map(|column| buf[(area.x + column, area.y + row)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    (text, scrollbars)
}

#[test]
fn wide_whole_layout_keeps_real_preview_list_reader_and_agent_visible() {
    let (mut pane, log) = marked_mail_pane();
    pane.open_mut().unwrap().view = View::Read(Box::new(Reading {
        account: 0,
        folder: "INBOX".into(),
        uid_validity: 9,
        uid: 1,
        raw: b"Subject: opened\r\n\r\nOpened body stays".to_vec(),
        message: Box::new(Message {
            subject: "Opened message".into(),
            text: "Opened body stays while list selection changes.".into(),
            ..Message::default()
        }),
        has_page: false,
        scroll: 0,
        layout: ReadingLayout::default(),
        save: None,
    }));
    pane.region = MailRegion::List;

    let (screen, _) = draw_reading(&mut pane, Rect::new(0, 0, 120, 36));
    assert!(screen.contains("Message list"), "{screen}");
    assert!(screen.contains("Reader"), "{screen}");
    assert!(screen.contains("Real preview body 3"), "{screen}");
    assert!(screen.contains("Opened body stays"), "{screen}");
    assert!(screen.contains("Mail Agent"), "{screen}");

    let before_reads = log
        .lock()
        .unwrap()
        .iter()
        .filter(|command| command.starts_with("UID FETCH"))
        .count();
    press(&mut pane, KeyCode::Down);
    let open = pane.open_mut().unwrap();
    assert_eq!(open.boxes[0].cursor.selected, 1);
    let View::Read(reading) = &open.view else {
        panic!("reader disappeared after list selection")
    };
    assert_eq!(
        reading.uid, 1,
        "arrow selection must not replace the reader"
    );
    let after_reads = log
        .lock()
        .unwrap()
        .iter()
        .filter(|command| command.starts_with("UID FETCH"))
        .count();
    assert_eq!(
        after_reads, before_reads,
        "arrow selection must not read mail"
    );
}

#[test]
fn compact_regions_cycle_and_resize_back_without_losing_state() {
    let (mut pane, _) = marked_mail_pane();
    let (list, _) = draw_reading(&mut pane, Rect::new(0, 0, 60, 16));
    assert!(
        list.contains("Message list") && list.contains("compact"),
        "{list}"
    );

    press(&mut pane, KeyCode::F(6));
    let (content, _) = draw_reading(&mut pane, Rect::new(0, 0, 60, 16));
    assert!(content.contains("Select a message"), "{content}");

    press(&mut pane, KeyCode::F(6));
    let (agent, _) = draw_reading(&mut pane, Rect::new(0, 0, 60, 16));
    assert!(agent.contains("Mail Agent"), "{agent}");

    let selected = pane.open_mut().unwrap().boxes[0].selected().unwrap().uid;
    let (wide, _) = draw_reading(&mut pane, Rect::new(0, 0, 120, 36));
    assert!(
        wide.contains("Message list") && wide.contains("Mail Agent"),
        "{wide}"
    );
    assert_eq!(
        pane.open_mut().unwrap().boxes[0].selected().unwrap().uid,
        selected
    );
}

#[test]
fn reader_folds_only_an_empty_agent_and_keeps_the_cjk_caret_visible() {
    let mut pane = MailPane::reading_for_test("message".into());
    let area = Rect::new(7, 4, 120, 36);
    let (screen, _) = draw_reading(&mut pane, area);
    assert!(screen.contains("Ctrl+J"));
    assert_eq!(pane.whole_layout.agent.height, 1);
    let folded = pane.whole_layout.content.height;
    ctrl(&mut pane, 'j');
    let input = "请总结".repeat(20);
    typed(&mut pane, &input);
    let mut buf = Buffer::empty(area);
    pane.render(area, &mut buf, true, &mut Vec::new());
    assert!(pane.whole_layout.content.height < folded);
    let cursor = robotou_core::caret::position(&buf, area).unwrap();
    assert_eq!(cursor.y, area.bottom() - 1);
    assert_eq!(buf[(cursor.x - 2, cursor.y)].symbol(), "结");
    assert!(pane
        .hints()
        .iter()
        .any(|(_, label)| label == "Send to Mail Agent"));
    press(&mut pane, KeyCode::Esc);
    draw_reading(&mut pane, area);
    assert_eq!(pane.region, MailRegion::Content);
    assert_eq!(pane.open_mut().unwrap().agent.input, input);
    assert!(pane.whole_layout.agent.height > 1);
    ctrl(&mut pane, 'j');
    ctrl(&mut pane, 'u');
    press(&mut pane, KeyCode::Esc);
    draw_reading(&mut pane, area);
    assert_eq!(pane.whole_layout.content.height, folded);
}

#[test]
fn reader_navigation_does_not_decide_a_pending_action() {
    let mut pane = MailPane::agent_controls_for_test();
    let area = Rect::new(7, 4, 120, 36);
    draw_reading(&mut pane, area);
    assert_eq!(pane.esc_hint(), "Reject");
    press(&mut pane, KeyCode::F(6));
    draw_reading(&mut pane, area);
    assert_eq!(pane.region, MailRegion::List);
    assert!(pane.whole_layout.agent.height > 1);
    let agent = &pane.open_mut().unwrap().agent;
    assert!(agent.session.pending_action().is_some());
    assert!(agent.last_draft().is_some());
}

#[test]
fn compact_reader_clicks_change_focus_once_and_ignore_hidden_controls() {
    let mut pane = MailPane::reading_for_test("message".into());
    let area = Rect::new(7, 4, 54, 20);
    let click = |pane: &mut MailPane, rect: Rect| {
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            pane.handle_mouse(
                MouseEvent {
                    kind,
                    column: rect.x + 1,
                    row: rect.y,
                    modifiers: KeyModifiers::NONE,
                },
                &mut Ctx::new(),
            );
        }
    };
    draw_reading(&mut pane, area);
    assert_eq!(pane.whole_layout.tabs.len(), 3);
    let list = pane.whole_layout.tabs[0].0;
    assert_eq!((list.x, list.y), (0, 0));
    click(&mut pane, list);
    draw_reading(&mut pane, area);
    assert_eq!(pane.region, MailRegion::List);
    assert!(pane
        .hints()
        .iter()
        .any(|(k, label)| k == "Enter" && label == "read"));
    let card = pane.whole_layout.list_hits[1].0;
    let View::Read(r) = &mut pane.open_mut().unwrap().view else {
        panic!()
    };
    r.layout.category_hit = Some(card);
    click(&mut pane, card);
    assert!(pane.outgoing.is_none());
    assert_eq!(pane.open_mut().unwrap().boxes[0].cursor.selected, 1);
    press(&mut pane, KeyCode::Char(' '));
    assert_eq!(pane.esc_hint(), "clear");
    press(&mut pane, KeyCode::Esc);
    assert_eq!(pane.region, MailRegion::List);
    press(&mut pane, KeyCode::Esc);
    assert_eq!(pane.region, MailRegion::Content);
    draw_reading(&mut pane, area);
    let agent = pane.whole_layout.tabs[2].0;
    click(&mut pane, agent);
    draw_reading(&mut pane, area);
    assert!(pane.open_mut().unwrap().agent.focused);
    assert_eq!(pane.whole_layout.agent.y, 1);
    ctrl(&mut pane, 'g');
    for mut event in [
        key(KeyCode::F(6)),
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
    ] {
        event.kind = KeyEventKind::Repeat;
        pane.handle_key(event, &mut Ctx::new());
    }
    draw_reading(&mut pane, area);
    assert_eq!(pane.region, MailRegion::Content);
    assert_eq!(pane.whole_layout.tabs.len(), 2);
    press(&mut pane, KeyCode::Delete);
    draw_reading(&mut pane, area);
    assert!(pane.open_mut().unwrap().confirm.is_some());
    assert!(pane.whole_layout.tabs.is_empty());
    assert!(!pane.hints().iter().any(|(k, _)| k == "F6"));
}

#[test]
fn single_click_reads_once_even_if_followed_by_double_click() {
    let (mut pane, log, imap_fixture, smtp_fixture, dir) = marked_mail_pane_owned();
    draw_reading(&mut pane, Rect::new(0, 0, 120, 30));
    let second = pane.whole_layout.list_hits[1].0;
    let event = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: second.x + 2,
        row: second.y + 1,
        modifiers: KeyModifiers::NONE,
    };
    pane.handle_mouse(event, &mut Ctx::new());
    assert_eq!(pane.open_mut().unwrap().boxes[0].cursor.selected, 1);

    let worker = &pane.open_mut().unwrap().boxes[0].worker;
    assert!(worker.send(Request::Folders));
    wait_for_folders(worker, "single-click completion boundary");
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|cmd| cmd.starts_with("UID FETCH"))
            .count(),
        1
    );

    let mut ctx = Ctx::new();
    ctx.set_double_click(true);
    pane.handle_mouse(event, &mut ctx);
    let worker = &pane.open_mut().unwrap().boxes[0].worker;
    assert!(worker.send(Request::Folders));
    wait_for_folders(worker, "double-click completion boundary");
    let reads = log
        .lock()
        .unwrap()
        .iter()
        .filter(|command| command.starts_with("UID FETCH"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(reads.len(), 1, "explicit open must issue exactly one read");
    assert!(reads[0].starts_with("UID FETCH 2 "), "{reads:?}");

    drop(pane);
    drop(imap_fixture);
    drop(smtp_fixture);
    drop(dir);
}

#[test]
fn compact_list_renders_confirmation_status_cancel_and_outcome() {
    let (mut pane, _) = marked_mail_pane();
    press(&mut pane, KeyCode::Delete);
    let (asked, _) = draw_reading(&mut pane, Rect::new(7, 4, 60, 16));
    assert!(
        asked.contains("Delete this message from me@example.com?"),
        "{asked}"
    );
    press(&mut pane, KeyCode::Char('n'));
    let (kept, _) = draw_reading(&mut pane, Rect::new(7, 4, 60, 16));
    assert!(kept.contains("kept"), "{kept}");

    press(&mut pane, KeyCode::Char('X'));
    let (remove, _) = draw_reading(&mut pane, Rect::new(7, 4, 60, 16));
    assert!(remove.contains("Remove this account"), "{remove}");
    press(&mut pane, KeyCode::Char('n'));
    assert!(draw_reading(&mut pane, Rect::new(7, 4, 60, 16))
        .0
        .contains("kept"));
}

#[test]
fn list_wheel_and_measured_page_survive_redraw() {
    let (mut pane, _) = marked_mail_pane();
    {
        let b = &mut pane.open_mut().unwrap().boxes[0];
        b.messages = (1..=20)
            .rev()
            .map(|uid| Summary {
                uid,
                subject: format!("message {uid}"),
                preview: message::MessagePreview::available(format!("preview {uid}")),
                ..Summary::default()
            })
            .collect();
        b.total = 20;
    }
    let area = Rect::new(9, 3, 60, 16);
    let (before, _) = draw_reading(&mut pane, area);
    assert!(before.contains("message 20"), "{before}");
    let local = pane.whole_layout.list;
    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: local.x + 2,
            row: local.y + 8,
            modifiers: KeyModifiers::NONE,
        },
        &mut Ctx::new(),
    );
    let (after, _) = draw_reading(&mut pane, area);
    assert!(!after.contains("message 20"), "{after}");
    pane.set_scrollbar(robotou_core::ScrollbarPart::MailList, 8);
    let (bar_redraw, _) = draw_reading(&mut pane, area);
    assert!(!bar_redraw.contains("message 20"), "{bar_redraw}");
    assert_eq!(pane.open_mut().unwrap().boxes[0].cursor.top, 8);
    let page = pane.open_mut().unwrap().boxes[0].cursor.page;
    assert!(page > 1);
    press(&mut pane, KeyCode::PageDown);
    assert_eq!(pane.open_mut().unwrap().boxes[0].cursor.selected, page);
}

#[test]
fn composer_scroll_is_independent_and_keeps_focused_body_and_controls_reachable() {
    let (mut pane, _) = marked_mail_pane();
    let body = (0..40)
        .map(|n| format!("body line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    pane.compose(
        0,
        Draft {
            to: "alice@example.com".into(),
            subject: "Long draft".into(),
            body,
            ..Draft::default()
        },
        None,
    );
    if let View::Compose(compose) = &mut pane.open_mut().unwrap().view {
        compose.form.focus = 5;
    }
    let (at_end, _) = draw_reading(&mut pane, Rect::new(0, 0, 120, 28));
    assert!(at_end.contains("Ctrl+S save draft"), "{at_end}");
    assert!(at_end.contains("body line 39"), "{at_end}");
    let before = match &pane.open_mut().unwrap().view {
        View::Compose(compose) => compose.scroll,
        _ => unreachable!(),
    };
    press(&mut pane, KeyCode::PageUp);
    let after = match &pane.open_mut().unwrap().view {
        View::Compose(compose) => compose.scroll,
        _ => unreachable!(),
    };
    assert!(after < before, "PageUp scrolls only the composer viewport");
    let (redrawn, _) = draw_reading(&mut pane, Rect::new(0, 0, 120, 28));
    let redrawn_scroll = match &pane.open_mut().unwrap().view {
        View::Compose(compose) => compose.scroll,
        _ => unreachable!(),
    };
    assert_eq!(
        redrawn_scroll, after,
        "redraw must preserve explicit paging"
    );
    assert!(!redrawn.contains("body line 39"), "{redrawn}");
    assert_eq!(pane.open_mut().unwrap().boxes[0].cursor.selected, 0);
}

#[test]
fn lock_drops_dirty_composer_content_from_the_tui() {
    let (mut pane, _, imap_fixture, smtp_fixture, dir) = marked_mail_pane_owned();
    pane.compose(
        0,
        Draft {
            to: "private-recipient@example.test".into(),
            subject: "private dirty subject".into(),
            body: "private dirty body".into(),
            ..Draft::default()
        },
        None,
    );
    assert!(text(&pane).contains("private dirty subject"));

    pane.lock();

    assert!(!matches!(pane.state, State::Open(_)));
    let locked = text(&pane);
    assert!(
        locked.contains("unsaved draft changes were not saved"),
        "{locked}"
    );
    assert!(!locked.contains("private dirty subject"), "{locked}");
    assert!(!locked.contains("private dirty body"), "{locked}");
    assert!(!locked.contains("private-recipient"), "{locked}");
    drop(pane);
    drop(imap_fixture);
    drop(smtp_fixture);
    drop(dir);
}

#[test]
fn dirty_compose_survives_region_focus_list_selection_and_agent_draft_guard() {
    let (mut pane, _) = marked_mail_pane();
    pane.compose(
        0,
        Draft {
            to: "alice@example.com".into(),
            subject: "Keep this draft".into(),
            body: "unsaved body".into(),
            ..Draft::default()
        },
        None,
    );
    draw_reading(&mut pane, Rect::new(0, 0, 120, 32));
    press(&mut pane, KeyCode::F(6)); // content -> Agent
    press(&mut pane, KeyCode::F(6)); // Agent -> list
    press(&mut pane, KeyCode::Down);
    press(&mut pane, KeyCode::Enter);
    let open = pane.open_mut().unwrap();
    assert_eq!(open.boxes[0].cursor.selected, 1);
    let View::Compose(compose) = &open.view else {
        panic!("dirty composer was replaced")
    };
    assert_eq!(compose.form.get(SUBJECT), "Keep this draft");
    assert!(text(&pane).contains("Save or discard"));

    pane.compose_agent_draft(crate::agent::ComposedDraft {
        account: "me@example.com".into(),
        mode: "new".into(),
        to: "other@example.com".into(),
        cc: String::new(),
        bcc: String::new(),
        subject: "Agent replacement".into(),
        body: "replacement".into(),
        in_reply_to: None,
        references: Vec::new(),
    });
    let View::Compose(compose) = &pane.open_mut().unwrap().view else {
        panic!()
    };
    assert_eq!(compose.form.get(SUBJECT), "Keep this draft");
}

#[test]
fn folder_and_move_selectors_are_visible_highlighted_and_scroll_in_compact_and_wide() {
    for area in [Rect::new(5, 3, 60, 14), Rect::new(5, 3, 120, 28)] {
        let mut pane = MailPane::reading_for_test("body".into());
        pane.region = MailRegion::List;
        draw_reading(&mut pane, area);
        press(&mut pane, KeyCode::Char('F'));
        assert_eq!(pane.region, MailRegion::Content);
        for _ in 0..35 {
            press(&mut pane, KeyCode::Down);
        }
        let (folders, _) = draw_reading(&mut pane, area);
        assert!(folders.contains("Folder 35"), "{folders}");
        let cursor = match &pane.open_mut().unwrap().view {
            View::Folders(cursor, _) => *cursor,
            _ => panic!("folder selector disappeared"),
        };
        assert!(cursor.top > 0, "selector should scroll: {cursor:?}");
        press(&mut pane, KeyCode::Esc);
        assert_eq!(pane.region, MailRegion::List);

        assert!(pane.run_command("mail.move", &[], &mut Ctx::new()));
        assert_eq!(pane.region, MailRegion::Content);
        for _ in 0..40 {
            press(&mut pane, KeyCode::Down);
        }
        let (moves, _) = draw_reading(&mut pane, area);
        assert!(moves.contains("Folder 40"), "{moves}");
        let cursor = match &pane.open_mut().unwrap().view {
            View::MoveFolders(cursor, _) => *cursor,
            _ => panic!("move selector disappeared"),
        };
        assert!(cursor.top > 0, "move selector should scroll: {cursor:?}");
        press(&mut pane, KeyCode::Enter);
        assert_eq!(pane.region, MailRegion::List);
        let (question, _) = draw_reading(&mut pane, area);
        assert!(question.contains("Move 1 messages?"), "{question}");
        press(&mut pane, KeyCode::Char('n'));
        assert!(draw_reading(&mut pane, area).0.contains("kept"));
    }
}

#[test]
fn folder_change_preserves_reader_but_uidvalidity_reset_closes_stale_identity() {
    let (mut pane, _) = marked_mail_pane();
    pane.open_mut().unwrap().view = View::Read(Box::new(Reading {
        account: 0,
        folder: "INBOX".into(),
        uid_validity: 9,
        uid: 3,
        raw: Vec::new(),
        message: Box::new(Message {
            subject: "Stable reader".into(),
            text: "body".into(),
            ..Message::default()
        }),
        has_page: false,
        scroll: 0,
        layout: ReadingLayout::default(),
        save: None,
    }));
    pane.go(Go::Folder {
        account: "me@example.com".into(),
        folder: "Archive".into(),
    });
    assert!(
        matches!(&pane.open_mut().unwrap().view, View::Read(reading) if reading.folder == "INBOX")
    );

    // Return the list identity to INBOX and then simulate a UIDVALIDITY reset there.
    {
        let open = pane.open_mut().unwrap();
        open.boxes[0].folder = "INBOX".into();
        open.boxes[0].uid_validity = 9;
    }
    pane.take_reply(
        0,
        Reply::List {
            folder: "INBOX".into(),
            messages: vec![Summary {
                uid: 3,
                subject: "same numeric UID, new mailbox".into(),
                ..Summary::default()
            }],
            total: 1,
            uid_validity: 10,
        },
    );
    assert!(matches!(pane.open_mut().unwrap().view, View::List));
    assert!(text(&pane).contains("mailbox identity changed"));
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

    pane.handle_key(key(KeyCode::Delete), &mut Ctx::new());
    let (screen, _) = draw_reading(&mut pane, area);
    assert!(pane.open_mut().unwrap().confirm.is_some());
    assert!(
        screen.contains("Delete this message from reader@example.com?"),
        "{screen}"
    );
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
    assert!(p.run_command("mail.reply", &[], &mut Ctx::new()));
    let shown = text(&p);
    assert!(shown.contains("New message from me@example.com"), "{shown}");
    assert!(
        shown.contains("Re: Lunch") && shown.contains("> Noon?"),
        "{shown}"
    );
    typed(&mut p, "Yes.");
    press(&mut p, KeyCode::F(8));
    press(&mut p, KeyCode::Char('y'));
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
    press(&mut p, KeyCode::Delete);
    assert!(text(&p).contains("Delete this message from me@example.com?"));
    press(&mut p, KeyCode::Char('n'));
    assert!(text(&p).contains("kept"));
    press(&mut p, KeyCode::Delete);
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
    p.run_command("mail.paste", &["me@icloud.com\n".into()], &mut Ctx::new());
    press(&mut p, KeyCode::Tab);
    assert_eq!(form(&mut p).get(IMAP_HOST), "imap.mail.me.com");
}

#[test]
fn gmail_is_not_offered_or_submitted_as_a_new_account() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = opened(dir.path());
    press(&mut p, KeyCode::Char('A'));
    let f = form(&mut p);
    f.choose(SIGN_IN, "Google");
    assert_eq!(f.get(SIGN_IN), BY_PASSWORD);
    typed(&mut p, "me@GoogleMail.com");
    press(&mut p, KeyCode::Tab);
    assert!(form(&mut p).get(IMAP_HOST).is_empty());
    // Previously filled servers must not let a changed address through.
    form(&mut p).set(ADDRESS, "user@GMAIL.com");
    form(&mut p).set(IMAP_HOST, "imap.example.test");
    form(&mut p).set(SMTP_HOST, "smtp.example.test");
    ctrl(&mut p, 's');
    assert_eq!(
        p.message,
        Some(("Adding Gmail accounts is not supported.".to_string(), true))
    );
    assert_eq!(form(&mut p).get(ADDRESS), "user@GMAIL.com");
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
    let mut ctx = Ctx::new();
    p.tick_ctx(&mut ctx);
    p.tick_ctx(&mut ctx);
    let offers = ctx.take_requests().into_iter().filter(|r| matches!(r,
        robotou_core::pane::Request::Run {command, args} if command.as_str()=="sync.offer_calendar" && args.is_empty()
    )).count();
    assert_eq!(offers, 1);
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
        ticket: None,
        countdown: None,
        saving_draft: false,
        in_reply_to: None,
        references: Vec::new(),
        back: None,
        local: Default::default(),
        draft_uid: None,
        scroll: 0,
        follow_caret: true,
        page_rows: 1,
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
        ticket: None,
        countdown: None,
        saving_draft: false,
        in_reply_to: None,
        references: Vec::new(),
        back: None,
        local: Default::default(),
        draft_uid: None,
        scroll: 0,
        follow_caret: true,
        page_rows: 1,
    };
    let vault = Vault::create(&dir.path().join("vault"), "long passphrase", Cost::MIN).unwrap();
    let mut pane = MailPane::new();
    pane.seen = pane.keyring.unlock(Unlocked {
        key: vault.key().clone(),
        passphrase: Zeroizing::new("long passphrase".into()),
    });
    pane.state = State::Open(Box::new(Open {
        offer_calendar: false,
        vault,
        boxes: Vec::new(),
        current: 0,
        view: View::Compose(Box::new(compose)),
        confirm: None,
        bulks: std::collections::HashMap::new(),
        next_bulk: 1,
        next_compose_id: 2,
        pending_draft_saves: std::collections::VecDeque::new(),
        pending_mutations: Vec::new(),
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
    let shown = with_lang(Lang::ZhCn, || send_error(&error));
    assert!(
        shown.contains(&missing.to_string_lossy().into_owned()),
        "{shown}"
    );
    assert!(shown.contains("无法附加"), "{shown}");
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

    press(&mut p, KeyCode::Char('n'));
    typed(&mut p, "ann@example.com");
    for _ in 0..4 {
        press(&mut p, KeyCode::Tab);
    }
    typed(&mut p, "Draft text");
    p.open_mut().unwrap().boxes[0]
        .worker
        .local()
        .unwrap()
        .set_undo_seconds(0)
        .unwrap();
    ctrl_enter(&mut p);
    // Esc while it is sent does not leave it.
    press(&mut p, KeyCode::Esc);
    assert!(
        text(&p).contains("Undo send") || text(&p).contains("Sending ·"),
        "{}",
        text(&p)
    );
    wait(&mut p, "the failure", |p| {
        text(p).contains("may not have been sent — check Sent")
    });
    let shown = text(&p);
    assert!(!shown.contains("not sent"), "{shown}");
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
fn quick_new_mail_uses_the_reader_and_keeps_drafts_and_questions() {
    let mut pane = MailPane::reading_for_test("original".into());
    let mut ctx = Ctx::new();
    let open = pane.open_mut().unwrap();
    open.confirm = Some(Confirm::Discard);
    assert!(pane.run_command("mail.new", &[], &mut ctx));
    assert!(pane.open_mut().unwrap().confirm.take().is_some());
    assert!(matches!(pane.open_mut().unwrap().view, View::Read(_)));
    assert!(pane.run_command("mail.new", &[], &mut ctx));
    let View::Compose(c) = &mut pane.open_mut().unwrap().view else {
        panic!("composer missing")
    };
    assert_eq!(c.account, 0);
    assert!(!c.sending);
    let first = c.id;
    c.form.set(SUBJECT, "keep this draft");
    pane.region = MailRegion::List;
    assert!(pane.run_command("mail.new", &[], &mut ctx));
    assert!(matches!(pane.region, MailRegion::Content));
    let View::Compose(c) = &pane.open_mut().unwrap().view else {
        panic!("lost draft")
    };
    assert_eq!(c.id, first);
    assert_eq!(c.form.get(SUBJECT), "keep this draft");
    assert!(ctx.take_requests().is_empty());
}

#[test]
fn compact_account_form_shows_fields_and_keeps_input_on_validation_errors() {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    press(&mut pane, KeyCode::Char('A'));
    let (screen, _) = draw_reading(&mut pane, Rect::new(7, 2, 55, 18));
    assert!(
        screen.contains("Add a mail account") && screen.contains("Address"),
        "{screen}"
    );
    press(&mut pane, KeyCode::Tab);
    typed(&mut pane, "Test name");
    ctrl(&mut pane, 's');
    assert_eq!(form(&mut pane).focused_label(), ADDRESS);
    assert_eq!(form(&mut pane).get(NAME), "Test name");
    typed(&mut pane, "test@example.com");
    ctrl(&mut pane, 's');
    assert_eq!(form(&mut pane).focused_label(), PASSWORD);
    form(&mut pane).set(PASSWORD, "test");
    form(&mut pane).set(SMTP_PORT, "invalid");
    ctrl(&mut pane, 's');
    assert_eq!(form(&mut pane).focused_label(), SMTP_PORT);
    press(&mut pane, KeyCode::Esc);
    assert!(pane.message.is_none());
    assert!(matches!(pane.open_mut().unwrap().view, View::List));
    assert!(pane.open_mut().unwrap().boxes.is_empty());
}

#[test]
fn quick_new_mail_waits_for_unlock_and_handles_an_empty_vault() {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    pane.lock_on_purpose();
    assert!(pane.run_command("mail.new", &[], &mut Ctx::new()));
    assert!(matches!(pane.state, State::Locked(_)));
    assert_eq!(pane.go, Some(Go::New));
    typed(&mut pane, "long passphrase");
    press(&mut pane, KeyCode::Enter);
    pane.settle();
    assert!(matches!(pane.open_mut().unwrap().view, View::AddAccount(_)));
    assert!(pane.go.is_none());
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
        asked(&mut panel, KeyCode::Char('n')),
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
    for pane in [&mut panel, &mut tab] {
        assert!(pane
            .context_menu()
            .iter()
            .all(|item| item.command.as_str() != "mail.web" && item.key != "W"));
        assert!(asked(pane, KeyCode::Char('W')).is_empty());
    }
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
fn reading_never_launches_a_browser_for_html_or_text() {
    PAGES.lock().unwrap().clear();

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
        assert!(p.toolbar().is_empty());
        assert!(!p
            .context_menu()
            .iter()
            .any(|i| i.command.as_str() == "mail.page"));
        assert_eq!(p.rich_mail().is_some(), has_page);
        for code in ['o', 'O'] {
            press(&mut p, KeyCode::Char(code));
            assert!(p.wants_esc());
            let expected = if has_page {
                "Rich preview is available in the GUI window."
            } else {
                "text only"
            };
            assert!(text(&p).contains(expected));
        }
        assert!(p.run_command("mail.page", &[], &mut Ctx::new()));
    }
    assert!(PAGES.lock().unwrap().is_empty());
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
    press(&mut p, KeyCode::Char('n'));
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
    let agent = pane.whole_layout.agent;
    let mut ctx = Ctx::new();
    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: agent.right() - 1,
            row: agent.y,
            modifiers: KeyModifiers::NONE,
        },
        &mut ctx,
    );
    assert!(ctx.take_requests().iter().any(|r|matches!(r,robotou_core::pane::Request::Run{command,args} if command.as_str()=="settings.agent" && args.is_empty())));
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
fn tui_search_shows_the_newest_partial_results_notice() {
    let (mut pane, _) = marked_mail_pane();
    let mailbox = &mut pane.open_mut().unwrap().boxes[0];
    mailbox.search_active = true;
    mailbox.search_truncated = true;
    mailbox.total = mailbox.messages.len() as u32;
    let rendered = text(&pane);
    assert!(rendered.contains("showing newest"), "{rendered}");
    assert!(rendered.contains("of more"), "{rendered}");
}

#[test]
fn tui_approximate_search_does_not_claim_the_newest_matches() {
    let (mut pane, _) = marked_mail_pane();
    let mailbox = &mut pane.open_mut().unwrap().boxes[0];
    mailbox.search_active = true;
    mailbox.search_truncated = true;
    mailbox.search_approximate = true;
    let rendered = text(&pane);
    assert!(rendered.contains("recent matches"), "{rendered}");
    assert!(rendered.contains("more may exist"), "{rendered}");
    assert!(!rendered.contains("showing newest"), "{rendered}");
}

#[test]
fn tui_search_threading_drafts_and_folder_management() {
    let (mut pane, log) = marked_mail_pane();
    {
        let mailbox = &mut pane.open_mut().unwrap().boxes[0];
        mailbox.folders.push(Folder {
            name: "Drafts".into(),
            shown: "Drafts".into(),
            delimiter: Some("/".into()),
            special_use: false,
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

    ctrl(&mut pane, 'f');
    typed(&mut pane, "conversation");
    press(&mut pane, KeyCode::Enter);
    assert!(pane.open_mut().unwrap().boxes[0].search_active);
    wait(&mut pane, "search command", |_| {
        log.lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("SEARCH"))
    });

    press(&mut pane, KeyCode::Char('n'));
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
    mutations: Arc<std::sync::Mutex<Vec<crate::agent::MailMutation>>>,
}

impl crate::agent::MailBackend for TestAgentBackend {
    fn list_accounts(&mut self) -> Result<Vec<crate::agent::MailAccountInfo>, String> {
        Ok(vec![crate::agent::MailAccountInfo {
            address: "me@example.com".into(),
            display_name: "Me".into(),
            active: true,
        }])
    }

    fn list_folders(
        &mut self,
        _account: &str,
    ) -> Result<Vec<crate::agent::MailFolderInfo>, String> {
        Ok(vec![crate::agent::MailFolderInfo {
            name: "INBOX".into(),
            shown: "INBOX".into(),
            delimiter: Some("/".into()),
            special_use: false,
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
    ) -> Result<crate::agent::MailListPage, String> {
        Ok(crate::agent::MailListPage {
            account: account.into(),
            folder: folder.into(),
            uid_validity: 1,
            total: 0,
            messages: Vec::new(),
            truncated: false,
            examined: 0,
        })
    }

    fn search_messages(
        &mut self,
        account: &str,
        folder: &str,
        _filter: &robotou_mail::SearchFilter,
        _limit: u32,
    ) -> Result<crate::agent::MailListPage, String> {
        Ok(crate::agent::MailListPage {
            account: account.into(),
            folder: folder.into(),
            uid_validity: 1,
            total: 0,
            messages: Vec::new(),
            truncated: false,
            examined: 0,
        })
    }

    fn read_message(
        &mut self,
        _account: &str,
        _folder: &str,
        _uid: u32,
    ) -> Result<crate::agent::MailMessageDetail, String> {
        Err("not found".into())
    }

    fn execute_mutation(&mut self, action: &crate::agent::MailMutation) -> Result<String, String> {
        self.mutations.lock().unwrap().push(action.clone());
        Ok("ok".into())
    }
}

struct StalledAgentBackend {
    base: TestAgentBackend,
    stall: Arc<std::sync::atomic::AtomicBool>,
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

impl crate::agent::MailBackend for StalledAgentBackend {
    fn list_accounts(&mut self) -> Result<Vec<crate::agent::MailAccountInfo>, String> {
        self.base.list_accounts()
    }

    fn list_folders(&mut self, account: &str) -> Result<Vec<crate::agent::MailFolderInfo>, String> {
        if self.stall.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = self.entered.send(());
            self.release
                .recv()
                .map_err(|_| "test release channel closed".to_string())?;
        }
        self.base.list_folders(account)
    }

    fn list_messages(
        &mut self,
        account: &str,
        folder: &str,
        limit: u32,
    ) -> Result<crate::agent::MailListPage, String> {
        self.base.list_messages(account, folder, limit)
    }

    fn search_messages(
        &mut self,
        account: &str,
        folder: &str,
        filter: &robotou_mail::SearchFilter,
        limit: u32,
    ) -> Result<crate::agent::MailListPage, String> {
        self.base.search_messages(account, folder, filter, limit)
    }

    fn read_message(
        &mut self,
        account: &str,
        folder: &str,
        uid: u32,
    ) -> Result<crate::agent::MailMessageDetail, String> {
        self.base.read_message(account, folder, uid)
    }

    fn execute_mutation(&mut self, action: &crate::agent::MailMutation) -> Result<String, String> {
        self.base.execute_mutation(action)
    }

    fn folder_uid_validity(
        &mut self,
        _account: &str,
        _folder: &str,
    ) -> Result<Option<u32>, String> {
        Ok(Some(1))
    }
}

#[test]
fn unfocused_tui_mail_agent_keeps_running_and_results_remain_visible() {
    use robotou_agent::testing::Reply as FakeReply;

    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    let provider = TestAgentProvider::new(vec![FakeReply::text(&[
        "Finished while Mail was not focused.",
    ])]);
    let session = crate::agent::MailAgentSession::with_provider(
        crate::agent::MailAgentConfig::from_toml("").unwrap(),
        provider,
        Arc::new(std::sync::Mutex::new(TestAgentBackend {
            mutations: Arc::new(std::sync::Mutex::new(Vec::new())),
        })),
    );
    pane.set_agent_session_for_test(session);
    ctrl(&mut pane, 'j');
    typed(&mut pane, "Run in the background");
    press(&mut pane, KeyCode::Enter);
    pane.open_mut().unwrap().agent.focused = false;

    wait(
        &mut pane,
        "background TUI Agent result",
        |pane| matches!(&pane.state, State::Open(open) if !open.agent.session.is_busy()),
    );
    let result_visible = match &pane.state {
        State::Open(open) => open.agent.session.items().iter().any(|item| {
            matches!(item, crate::agent::MailChatItem::Assistant { text, .. }
                if text.contains("Finished while Mail was not focused"))
        }),
        _ => false,
    };
    assert!(result_visible);
}

#[test]
fn rejecting_agent_action_never_holds_keyring_during_next_confirmation_preparation() {
    use robotou_agent::testing::{turn as make_turn, Reply as FakeReply};
    use robotou_agent::{Block, StopReason};

    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    let provider = TestAgentProvider::new(vec![FakeReply::turn(make_turn(
        vec![
            Block::ToolUse {
                id: "first".into(),
                name: "mail_set_flags".into(),
                input: serde_json::json!({"folder": "INBOX", "uids": [1], "read": true}),
            },
            Block::ToolUse {
                id: "second".into(),
                name: "mail_delete_messages".into(),
                input: serde_json::json!({"folder": "INBOX", "uids": [1]}),
            },
        ],
        StopReason::ToolUse,
        None,
    ))]);
    let stall = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let session = crate::agent::MailAgentSession::with_provider(
        crate::agent::MailAgentConfig::from_toml("").unwrap(),
        provider,
        Arc::new(std::sync::Mutex::new(StalledAgentBackend {
            base: TestAgentBackend {
                mutations: Arc::new(std::sync::Mutex::new(Vec::new())),
            },
            stall: Arc::clone(&stall),
            entered: entered_tx,
            release: release_rx,
        })),
    );
    pane.set_agent_session_for_test(session);
    ctrl(&mut pane, 'j');
    typed(&mut pane, "two actions");
    press(&mut pane, KeyCode::Enter);
    wait(
        &mut pane,
        "first confirmation",
        |pane| matches!(&pane.state, State::Open(open) if open.agent.session.pending_action().is_some()),
    );

    stall.store(true, std::sync::atomic::Ordering::SeqCst);
    press(&mut pane, KeyCode::Char('n'));
    entered_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("next confirmation preparation reached the stalled backend");

    let old_generation = pane.seen;
    let locked_generation = pane.keyring.lock();
    assert_ne!(locked_generation, old_generation);
    assert!(!pane.keyring.is_generation_unlocked(old_generation));
    release_tx.send(()).unwrap();
    assert!(pane.tick(), "pane follows the completed explicit lock");
    assert!(matches!(pane.state, State::Locked(_)));
}

#[test]
fn real_mail_pane_agent_handlers_finish_without_keyring_reentry_deadlock() {
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use robotou_agent::testing::Reply as FakeReply;

        let make_pane = || {
            let dir = tempfile::tempdir().unwrap();
            opened(dir.path())
        };
        let backend = || -> Arc<Mutex<dyn crate::agent::MailBackend>> {
            Arc::new(Mutex::new(TestAgentBackend {
                mutations: Arc::new(Mutex::new(Vec::new())),
            }))
        };

        // Submit through MailPane::handle_key with a session bound to the pane's keyring.
        let mut submit = make_pane();
        let provider = TestAgentProvider::new(vec![FakeReply::text(&["done"])]);
        let session = crate::agent::MailAgentSession::with_provider(
            crate::agent::MailAgentConfig::from_toml("").unwrap(),
            provider,
            backend(),
        );
        submit.set_agent_session_for_test(session);
        ctrl(&mut submit, 'j');
        typed(&mut submit, "hello");
        press(&mut submit, KeyCode::Enter);
        submit.lock_on_purpose();

        // Approve and reject through the real keyboard handler, then lock afterwards.
        for decision in ['y', 'n'] {
            let mut pane = make_pane();
            let mut session = crate::agent::MailAgentSession::new(
                crate::agent::MailAgentConfig::from_toml("").unwrap(),
                backend(),
            );
            session.seed_controls_for_test();
            pane.set_agent_session_for_test(session);
            pane.open_mut().unwrap().agent.focused = true;
            pane.region = MailRegion::Agent;
            press(&mut pane, KeyCode::Char(decision));
            pane.lock_on_purpose();
        }

        // Mouse approval and rejection use the same production routing and rendered hit boxes.
        for approve in [true, false] {
            let mut pane = make_pane();
            let mut session = crate::agent::MailAgentSession::new(
                crate::agent::MailAgentConfig::from_toml("").unwrap(),
                backend(),
            );
            session.seed_controls_for_test();
            pane.set_agent_session_for_test(session);
            let area = Rect::new(0, 0, 80, 24);
            let mut buf = Buffer::empty(area);
            pane.render(area, &mut buf, true, &mut Vec::new());
            let rect = if approve {
                pane.open_mut().unwrap().agent.approve_rect.unwrap()
            } else {
                pane.open_mut().unwrap().agent.reject_rect.unwrap()
            };
            pane.handle_mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: rect.x,
                    row: rect.y,
                    modifiers: KeyModifiers::NONE,
                },
                &mut Ctx::new(),
            );
            pane.lock_on_purpose();
        }
        done_tx.send(()).unwrap();
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("MailPane Agent keyboard/mouse handler deadlocked on the shared keyring");
}

#[test]
fn pending_agent_approval_survives_tui_lock_and_can_be_approved_after_unlock() {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    let mut session = crate::agent::MailAgentSession::new(
        crate::agent::MailAgentConfig::from_toml("").unwrap(),
        Arc::new(Mutex::new(TestAgentBackend {
            mutations: Arc::new(Mutex::new(Vec::new())),
        })),
    );
    session.seed_controls_for_test();
    pane.set_agent_session_for_test(session);
    let unlocked = pane.keyring.get().0.unwrap();

    pane.lock();
    assert!(matches!(pane.state, State::Locked(_)));
    assert!(pane
        .parked_agent
        .as_ref()
        .is_some_and(|agent| agent.session.pending_action().is_some()));

    pane.keyring.unlock(unlocked);
    wait(
        &mut pane,
        "mail reopened with pending approval",
        |pane| matches!(&pane.state, State::Open(open) if open.agent.session.pending_action().is_some()),
    );
    pane.open_mut().unwrap().agent.focused = true;
    pane.region = MailRegion::Agent;
    press(&mut pane, KeyCode::Char('y'));
    assert!(
        matches!(&pane.state, State::Open(open) if open.agent.session.pending_action().is_none())
    );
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
                name: "mail_set_flags".into(),
                input: serde_json::json!({ "folder": "INBOX", "uids": [1], "read": true }),
            }],
            StopReason::ToolUse,
            None,
        )),
        FakeReply::text(&["Marked the message read."]),
        FakeReply::turn(make_turn(
            vec![Block::ToolUse {
                id: "call_2".into(),
                name: "mail_delete_messages".into(),
                input: serde_json::json!({ "folder": "INBOX", "uids": [1], "permanent": true }),
            }],
            StopReason::ToolUse,
            None,
        )),
        FakeReply::text(&["Okay, left the message intact."]),
    ]);
    let mut session = crate::agent::MailAgentSession::with_provider(
        crate::agent::MailAgentConfig::from_toml("").unwrap(),
        provider,
        Arc::new(std::sync::Mutex::new(TestAgentBackend {
            mutations: Arc::clone(&mutations),
        })),
    );
    // This isolated Agent fixture has no real account worker, so seed the same current target a
    // configured pane would synchronize before sending.
    session.set_context_hint(Some("me@example.com".into()), Some("INBOX".into()));
    session.use_current_context_as_target().unwrap();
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
    typed(&mut pane, "Mark this message read");
    press(&mut pane, KeyCode::Enter);
    wait(
        &mut pane,
        "pending flag confirmation",
        |p| matches!(&p.state, State::Open(o) if o.agent.session.pending_action().is_some()),
    );
    assert!(mutations.lock().unwrap().is_empty());
    let rendered = draw_24(&mut pane);
    assert!(rendered.contains("Approve"), "{rendered}");
    assert!(rendered.contains("Reject"), "{rendered}");
    assert!(rendered.contains("Target"), "{rendered}");

    press(&mut pane, KeyCode::Char('y'));
    wait(
        &mut pane,
        "approved turn finishes",
        |p| matches!(&p.state, State::Open(o) if !o.agent.session.is_busy()),
    );
    assert_eq!(mutations.lock().unwrap().len(), 1);
    assert!(draw_24(&mut pane).contains("Marked the message read."));

    typed(&mut pane, "Delete this message");
    press(&mut pane, KeyCode::Enter);
    wait(
        &mut pane,
        "pending message delete confirmation",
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
    let session = crate::agent::MailAgentSession::with_provider(
        crate::agent::MailAgentConfig::from_toml("").unwrap(),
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
    let session = crate::agent::MailAgentSession::with_provider(
        crate::agent::MailAgentConfig::from_toml("").unwrap(),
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
        observed.contains("Undo in Outbox for 10s") && observed.contains("No recall"),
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
fn desktop_alerts_are_opt_in_content_free_and_failure_keeps_terminal_notifications() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let dir = tempfile::tempdir().unwrap();
    let mut p = opened(dir.path());
    p.desktop.sink = Some(|notice, _| {
        assert_eq!(notice.body, "New mail received");
        assert_eq!(notice.open, "Open Mail");
        CALLS.fetch_add(1, Ordering::SeqCst);
        desktop::Delivery::Unavailable
    });
    p.set_live_refresh(true);
    p.announce(11);
    let mut ctx = Ctx::new();
    p.tick_ctx(&mut ctx);
    assert_eq!(ctx.take_requests().len(), 1);
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
    p.set_desktop_notifications(true);
    p.announce(2);
    p.tick_ctx(&mut ctx);
    assert!(
        matches!(ctx.take_requests().as_slice(),[robotou_core::pane::Request::Notify(s)] if s=="2 new unread message(s)")
    );
    for _ in 0..100 {
        p.tick_ctx(&mut ctx);
        if matches!(ctx.take_requests().as_slice(),[robotou_core::pane::Request::Notify(s)] if s.contains("unavailable"))
        {
            assert_eq!(CALLS.load(Ordering::SeqCst), 1);
            p.announce(4);
            p.tick_ctx(&mut ctx);
            assert_eq!(ctx.take_requests().len(), 1);
            p.lock_on_purpose();
            p.tick_ctx(&mut ctx);
            assert_eq!(CALLS.load(Ordering::SeqCst), 1);
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("missing fallback");
}

#[test]
fn shared_service_handoff_keeps_watermark_and_profiles_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(imap_answers);
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "baseline", |p| text(p).contains("Lunch"));
    p.set_live_refresh(true);
    let State::Open(open) = &p.state else {
        unreachable!()
    };
    let owner = &open.boxes[0].worker;
    let other = Worker::shared(
        open.vault.accounts[0].clone(),
        open.vault.path(),
        &p.keyring,
        p.seen,
        true,
    );
    assert_eq!(owner.arrival_floor(12, 84), 0);
    other.watch_inbox(Some((&p.keyring, p.seen)));
    owner.watch_inbox(None);
    assert!(other.watching() && !owner.watching());
    assert_eq!(other.arrival_floor(12, 85), 84);
    let independent = Worker::shared(
        open.vault.accounts[0].clone(),
        &dir.path().join("second"),
        &p.keyring,
        p.seen,
        true,
    );
    independent.watch_inbox(Some((&p.keyring, p.seen)));
    assert!(other.watching());
    assert_eq!(independent.arrival_floor(12, 86), 0);
    assert_eq!(other.arrival_floor(13, 1), 0);
}

#[test]
fn shared_service_lock_or_client_drop_stops_queued_work() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for lock in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let block = Arc::new(AtomicBool::new(false));
        let hold = block.clone();
        let (entered, wait_for_entry) = channel();
        let (release, resume) = channel();
        let resume = Mutex::new(resume);
        let server = fake_imap_server(move |c| {
            if c.starts_with("LIST") && hold.swap(false, Ordering::SeqCst) {
                entered.send(()).unwrap();
                resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            imap_answers(c)
        });
        let mut p = opened_with_account(dir.path(), server.server());
        wait(&mut p, "inbox", |p| text(p).contains("Lunch"));
        let State::Open(open) = &p.state else {
            unreachable!()
        };
        let owner = &open.boxes[0].worker;
        let other = Worker::shared(
            open.vault.accounts[0].clone(),
            open.vault.path(),
            &p.keyring,
            p.seen,
            false,
        );
        block.store(true, Ordering::SeqCst);
        assert!(owner.send(Request::Folders));
        wait_for_entry.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(other.send(Request::DeleteFolder {
            name: "mock-only".into()
        }));
        let other = if lock {
            p.keyring.lock();
            Some(other)
        } else {
            drop(other);
            None
        };
        release.send(()).unwrap();
        assert!(matches!(
            owner.recv_timeout(Duration::from_secs(3)),
            Ok(Reply::Folders(_))
        ));
        if let Some(other) = other {
            assert!(matches!(
                other.recv_timeout(Duration::from_secs(3)),
                Ok(Reply::Failed {
                    request: Request::DeleteFolder { .. },
                    ..
                })
            ));
        }
        if !lock {
            assert!(owner.send(Request::Folders));
            assert!(matches!(
                owner.recv_timeout(Duration::from_secs(3)),
                Ok(Reply::Folders(_))
            ));
        } else {
            assert!(!owner.send(Request::Folders));
        }
        let seen = server
            .log()
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.starts_with("DELETE"));
        assert!(!seen, "must not dispatch after lock={lock} or client drop");
    }
}

#[test]
fn history_sparse_page_survives_an_expunged_anchor_and_rejects_new_epochs() {
    use robotou_mail::testing::{fixture_message, stateful_imap_server, MockImapState};
    let dir = tempfile::tempdir().unwrap();
    let mut state = MockImapState::default();
    let inbox = state.folder_mut("INBOX").unwrap();
    for i in 1..=110u32 {
        let uid = i * 1000003;
        inbox.push_with_uid(uid, &[], fixture_message(i), 1700000000);
    }
    let server = stateful_imap_server(state);
    let mut p = opened_with_account(dir.path(), server.server());
    wait(
        &mut p,
        "initial",
        |p| matches!(&p.state,State::Open(o) if o.boxes[0].messages.len()==50),
    );
    server
        .state()
        .lock()
        .unwrap()
        .folder_mut("INBOX")
        .unwrap()
        .messages
        .remove(60);
    press(&mut p, KeyCode::Char('M'));
    wait(
        &mut p,
        "older",
        |p| matches!(&p.state,State::Open(o) if o.boxes[0].messages.len()==100),
    );
    let b = &mut p.open_mut().unwrap().boxes[0];
    assert_eq!(b.messages[50].uid, 60 * 1000003);
    b.cursor.selected = 78;
    let selected = b.selected().unwrap().uid;
    b.marks.toggle(b.key(selected));
    server
        .state()
        .lock()
        .unwrap()
        .folder_mut("INBOX")
        .unwrap()
        .push_with_uid(120 * 1000003, &[], fixture_message(120), 1700000001);
    let jobs = p.scheduled_refresh(true, true);
    assert_eq!(jobs[0].recv_timeout(Duration::from_secs(5)), Ok(true));
    // The scheduler result is sent before the worker queues the UI reply.
    wait(&mut p, "refreshed newest message", |p| {
        matches!(&p.state, State::Open(o)
            if o.boxes[0].messages.first().is_some_and(|m| m.uid == 120 * 1000003))
    });
    let b = &p.open_mut().unwrap().boxes[0];
    assert_eq!(b.selected().unwrap().uid, selected);
    assert_eq!(b.marks.len(), 1);
    assert_eq!(b.messages[0].uid, 120 * 1000003);
    let epoch = b.uid_validity;
    server
        .state()
        .lock()
        .unwrap()
        .folder_mut("INBOX")
        .unwrap()
        .uid_validity += 1;
    press(&mut p, KeyCode::Char('M'));
    wait(
        &mut p,
        "reset",
        |p| matches!(&p.state,State::Open(o) if o.boxes[0].uid_validity!=epoch),
    );
    let b = &p.open_mut().unwrap().boxes[0];
    assert_eq!(b.messages.len(), 50);
    assert_eq!(b.marks.len(), 0);
}

#[test]
fn history_scrolling_appends_without_reloading_prior_headers() {
    use robotou_mail::testing::{more_than_200_messages, stateful_imap_server};
    let dir = tempfile::tempdir().unwrap();
    let server = stateful_imap_server(more_than_200_messages());
    let mut p = opened_with_account(dir.path(), server.server());
    wait(
        &mut p,
        "initial page",
        |p| matches!(&p.state,State::Open(o) if o.boxes[0].messages.len()==50),
    );
    let account = &mut p.open_mut().unwrap().boxes[0];
    account.cursor.selected = 49;
    let anchor = account.key(202);
    account.marks.toggle(anchor.clone());
    press(&mut p, KeyCode::End);
    press(&mut p, KeyCode::End);
    for n in [100, 150, 200, 250, 251] {
        wait(
            &mut p,
            "next page",
            |p| matches!(&p.state,State::Open(o) if o.boxes[0].messages.len()==n),
        );
        let b = &p.open_mut().unwrap().boxes[0];
        assert_eq!(
            b.selected().unwrap().uid,
            252 - (n / 50 - 1) as u32 * 50 - if n == 251 { 50 } else { 0 }
        );
        assert_eq!(b.marks.len(), 1);
        if n < 251 {
            press(&mut p, KeyCode::End);
        }
    }
    let b = &p.open_mut().unwrap().boxes[0];
    assert!(b.messages.iter().map(|m| m.uid).eq((1..=251).rev()));
    let log = server.log();
    let log = log.lock().unwrap();
    assert_eq!(
        log.iter()
            .filter(|s| s.contains("BODY.PEEK[HEADER]"))
            .count(),
        6
    );
    assert!(!log
        .iter()
        .any(|s| s.contains("STORE") || s.contains("BODY[]")));
}

#[test]
fn inbox_idle_yields_to_interactive_work_and_stops_on_lock() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let arrivals = AtomicUsize::new(0);
    let server = fake_imap_server(move |c| {
        if c == "CAPABILITY" {
            return vec!["* CAPABILITY IMAP4rev1 IDLE".into()];
        }
        if c.starts_with("SELECT") {
            return vec![
                format!(
                    "* {} EXISTS",
                    usize::from(arrivals.load(Ordering::SeqCst) > 0)
                ),
                "* OK [UIDVALIDITY 9] ok".into(),
            ];
        }
        if c == "IDLE" {
            return if arrivals.fetch_add(1, Ordering::SeqCst) == 0 {
                vec!["+ waiting\r\n* 1 EXISTS".into()]
            } else {
                vec!["+ waiting".into()]
            };
        }
        imap_answers(c)
    });
    let log = server.log();
    let count = |cmd: &str| {
        log.lock()
            .unwrap()
            .iter()
            .filter(|s| s.as_str() == cmd)
            .count()
    };
    let mut p = opened_with_account(dir.path(), server.server());
    wait(
        &mut p,
        "empty baseline",
        |p| matches!(&p.state,State::Open(o) if o.boxes[0].uid_validity==9),
    );
    assert_eq!(count("IDLE"), 0);
    p.set_live_refresh(true);
    wait(&mut p, "push and resume", |p| {
        count("IDLE") >= 2 && text(p).contains("Lunch")
    });
    assert_eq!(count("DONE"), 1);
    assert_eq!(p.title(), "Mail (1 unread)");
    let mut ctx = Ctx::new();
    p.tick_ctx(&mut ctx);
    assert!(
        matches!(ctx.take_requests().as_slice(),[robotou_core::pane::Request::Notify(s)] if s=="1 new unread message(s)")
    );
    p.open_mut().unwrap().boxes[0].refresh();
    wait(&mut p, "interactive refresh", |_| count("IDLE") >= 3);
    p.tick_ctx(&mut ctx);
    assert!(ctx.take_requests().is_empty());
    assert_eq!(count("DONE"), 2);
    p.set_live_refresh(false);
    wait(&mut p, "stop IDLE", |_| count("DONE") == 3);
    p.set_live_refresh(true);
    wait(&mut p, "re-enable IDLE", |_| count("IDLE") == 4);
    p.lock_on_purpose();
    wait(&mut p, "locked", |_| count("DONE") == 4);
    assert_eq!(p.title(), "Mail (locked)");
    let entries = log.lock().unwrap();
    let done = entries.iter().rposition(|s| s == "DONE").unwrap();
    assert!(entries[done + 1..].iter().all(|s| s == "LOGOUT"));
    assert_eq!(entries.iter().filter(|s| s.starts_with("LOGIN")).count(), 1);
    assert!(!entries.iter().any(|s| s.contains("STORE")));
}

#[test]
fn inbox_idle_flag_change_expunge_and_disconnect_are_not_new_deliveries() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let step = AtomicUsize::new(0);
    let server = fake_imap_server(move |c| {
        if c == "CAPABILITY" {
            return vec!["* CAPABILITY IMAP4rev1 IDLE".into()];
        }
        if c.starts_with("SELECT") {
            let n = usize::from(step.load(Ordering::SeqCst) < 2);
            return vec![format!("* {n} EXISTS"), "* OK [UIDVALIDITY 9] ok".into()];
        }
        if c == "IDLE" {
            let hint = match step.fetch_add(1, Ordering::SeqCst) {
                0 => "1 FETCH (FLAGS (\\Seen))",
                1 => "1 EXPUNGE",
                _ => "BYE closing",
            };
            return vec![format!("+ waiting\r\n* {hint}")];
        }
        if c.starts_with("FETCH") && step.load(Ordering::SeqCst) == 1 {
            return imap_answers(c)
                .iter()
                .map(|s| s.replace("FLAGS ()", "FLAGS (\\Seen)"))
                .collect();
        }
        imap_answers(c)
    });
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "baseline", |p| p.title() == "Mail (1 unread)");
    p.set_live_refresh(true);
    wait(
        &mut p,
        "seen",
        |p| matches!(&p.state,State::Open(o) if o.boxes[0].messages.first().is_some_and(|m|m.seen)),
    );
    assert_eq!(p.title(), "Mail");
    let log = server.log();
    wait(&mut p, "expunge", |p| {
        matches!(&p.state,State::Open(o) if o.boxes[0].messages.is_empty())
            && log.lock().unwrap().iter().filter(|c| *c == "IDLE").count() == 3
    });
    let jobs = p.scheduled_refresh(true, true);
    assert_eq!(jobs[0].recv_timeout(Duration::from_secs(5)), Ok(true));
    let mut ctx = Ctx::new();
    p.tick_ctx(&mut ctx);
    assert!(ctx.take_requests().is_empty());
    let entries = log.lock().unwrap();
    assert_eq!(entries.iter().filter(|s| s.starts_with("LOGIN")).count(), 2);
    assert_eq!(entries.iter().filter(|s| *s == "IDLE").count(), 3);
}

#[test]
fn inbox_idle_absent_or_rejected_keeps_polling_available() {
    for advertised in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let server = fake_imap_server(move |c| {
            if advertised && c == "CAPABILITY" {
                return vec!["* CAPABILITY IMAP4rev1 IDLE".into()];
            }
            if c == "IDLE" {
                return vec!["!NO unavailable".into()];
            }
            if c.starts_with("SELECT") {
                return vec!["* 1 EXISTS".into(), "* OK [UIDVALIDITY 7] ok".into()];
            }
            imap_answers(c)
        });
        let mut p = opened_with_account(dir.path(), server.server());
        wait(&mut p, "baseline", |p| text(p).contains("Lunch"));
        p.set_live_refresh(true);
        let log = server.log();
        wait(&mut p, "capability probe", |_| {
            log.lock()
                .unwrap()
                .iter()
                .any(|s| s == if advertised { "IDLE" } else { "CAPABILITY" })
        });
        for _ in 0..2 {
            let jobs = p.scheduled_refresh(true, true);
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].recv_timeout(Duration::from_secs(5)), Ok(true));
            p.tick();
        }
        let entries = log.lock().unwrap();
        assert_eq!(
            entries.iter().filter(|s| s.as_str() == "IDLE").count(),
            usize::from(advertised)
        );
        // A bare DONE outside a continuation is parsed by the fake server
        // as a tag with an empty command. Neither spelling is allowed.
        assert!(!entries.iter().any(|s| s == "DONE" || s.is_empty()));
    }
}

#[test]
fn inbox_partial_page_recounts_after_read_and_rejects_stale_status() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let calls = AtomicUsize::new(0);
    let server = fake_imap_server(move |c| {
        if c.starts_with("SELECT") {
            return vec!["* 130 EXISTS".into(), "* OK [UIDVALIDITY 77] ok".into()];
        }
        if c.starts_with("STATUS") {
            let (epoch, n) = match calls.fetch_add(1, Ordering::SeqCst) {
                0 => (77, 87),
                1 => (77, 84),
                _ => (78, 12),
            };
            return vec![format!(
                "* STATUS INBOX (MESSAGES 130 UNSEEN {n} UIDVALIDITY {epoch})"
            )];
        }
        imap_answers(c)
    });
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "baseline", |p| text(p).contains("Lunch"));
    assert_eq!(p.title(), "Mail (87 unread)");
    press(&mut p, KeyCode::Enter);
    wait(&mut p, "read and server recount", |p| {
        text(p).contains("Noon?") && p.title() == "Mail (84 unread)"
    });
    press(&mut p, KeyCode::Esc);
    p.open_mut().unwrap().boxes[0].refresh();
    wait(&mut p, "stale STATUS", |p| p.title() == "Mail");
}

#[test]
fn inbox_counts_and_arrival_marks_are_separate_for_every_account() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(imap_answers);
    let mut p = opened_with_account(dir.path(), server.server());
    let mut second = p.open_mut().unwrap().vault.accounts[0].clone();
    second.address = "other@example.com".into();
    p.add_account(second);
    wait(&mut p, "both inboxes", |p| p.title() == "Mail (2 unread)");
    let page = |uid| Reply::Inbox {
        folder: "INBOX".into(),
        uid_validity: 9,
        unread: Some(80),
        total: 200,
        push: false,
        messages: vec![Summary {
            uid,
            subject: "not for display".into(),
            ..Summary::default()
        }],
    };
    p.set_live_refresh(true);
    p.take_reply(0, page(200));
    p.take_reply(1, page(7));
    assert_eq!(p.arrivals, 0);
    p.take_reply(0, page(201));
    p.take_reply(1, page(8));
    p.take_reply(1, page(7));
    p.take_reply(1, page(8));
    assert_eq!(p.title(), "Mail (160 unread)");
    let mut ctx = Ctx::new();
    p.tick_ctx(&mut ctx);
    assert!(
        matches!(ctx.take_requests().as_slice(),[robotou_core::pane::Request::Notify(s)] if s=="2 new unread message(s)")
    );
    p.take_reply(1, page(10));
    p.keyring.lock();
    assert_eq!(p.title(), "Mail (locked)");
    p.tick_ctx(&mut ctx);
    assert!(ctx.take_requests().is_empty());
}

#[test]
fn inbox_badge_uses_server_unseen_not_the_loaded_page() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(|c| {
        if c.starts_with("SELECT") {
            return vec![
                "* 130 EXISTS".into(),
                "* OK [UIDVALIDITY 77] ok".into(),
                "* OK [UNSEEN 1] first unseen row".into(),
            ];
        }
        if c.starts_with("STATUS") {
            return vec!["* STATUS INBOX (MESSAGES 130 UNSEEN 87 UIDVALIDITY 77)".into()];
        }
        imap_answers(c)
    });
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "inbox", |p| text(p).contains("Lunch"));
    assert_eq!(p.title(), "Mail (87 unread)");
}

#[test]
fn inbox_arrivals_do_not_announce_initial_old_rows_or_uid_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(imap_answers);
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "inbox", |p| text(p).contains("Lunch"));
    let mut page = |epoch, ids: &[u32]| {
        p.message = None;
        p.take_reply(
            0,
            Reply::Inbox {
                folder: "INBOX".into(),
                total: ids.len() as u32,
                uid_validity: epoch,
                unread: None,
                push: false,
                messages: ids
                    .iter()
                    .map(|&uid| Summary {
                        uid,
                        subject: "Private fixture".into(),
                        ..Summary::default()
                    })
                    .collect(),
            },
        );
        p.message.take().map(|m| m.0)
    };
    assert_eq!(page(12, &[50]), None);
    assert_eq!(page(12, &[50, 49, 48]), None);
    assert_eq!(page(12, &[52, 50]), Some("1 new unread message(s)".into()));
    assert_eq!(page(12, &[52, 50]), None);
    assert_eq!(page(13, &[]), None);
    assert_eq!(page(13, &[1]), Some("1 new unread message(s)".into()));
    assert_eq!(page(0, &[2]), None);
}

#[test]
fn offline_cache_is_opt_in_and_searchable_after_restart_without_imap() {
    fn screen(p: &mut MailPane) -> String {
        let area = Rect::new(0, 0, 112, 18);
        let mut buf = Buffer::empty(area);
        p.render(area, &mut buf, true, &mut Vec::new());
        buf.content().iter().map(|c| c.symbol()).collect()
    }
    fn until(p: &mut MailPane, expected: &str) {
        for _ in 0..200 {
            p.tick();
            if screen(p).contains(expected) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("missing {expected}: {}", screen(p))
    }
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(|c| {
        if c.starts_with("SELECT") {
            return vec!["* 1 EXISTS".into(), "* OK [UIDVALIDITY 99] ok".into()];
        }
        if c.starts_with("UID FETCH") && !c.contains('<') {
            let body = MAIL
                .replace("Noon?", "Noon? 离线Needle")
                .replace("To: me@", "To: recipient1230@");
            return vec![format!(
                "* 1 FETCH (UID 7 BODY[] {{{}}}\r\n{body})",
                body.len()
            )];
        }
        imap_answers(c)
    });
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "inbox", |p| text(p).contains("Lunch"));
    assert!(p.run_command("mail.offline", &[], &mut Ctx::new()));
    until(&mut p, "Enable encrypted");
    assert!(
        screen(&mut p).contains("me@example.com"),
        "show which account will be cached"
    );
    typed(&mut p, "y");
    until(&mut p, "Lunch");
    let before = server.log().lock().unwrap().len();
    press(&mut p, KeyCode::Enter);
    until(&mut p, "Body not cached");
    press(&mut p, KeyCode::Esc);
    typed(&mut p, "dysu");
    assert!(p.open_mut().unwrap().confirm.is_none());
    assert_eq!(server.log().lock().unwrap().len(), before);
    let jobs = p.scheduled_refresh(true, true);
    assert_eq!(jobs.len(), 1);
    assert!(jobs[0].recv_timeout(Duration::from_secs(5)).unwrap());
    p.tick();
    assert!(!server
        .log()
        .lock()
        .unwrap()
        .iter()
        .any(|cmd| cmd.contains("STORE")));
    press(&mut p, KeyCode::Esc);
    press(&mut p, KeyCode::Enter);
    wait(&mut p, "body", |p| text(p).contains("Needle"));
    press(&mut p, KeyCode::Esc);
    assert!(p.run_command("mail.offline", &[], &mut Ctx::new()));
    until(&mut p, "Bodies: 1");
    typed(&mut p, "L");
    assert!(!screen(&mut p).contains("Lunch"));
    drop(p);
    drop(server);
    let mut p = MailPane::with(
        Some(dir.path().join("mail/accounts.json")),
        Cost::MIN,
        Clipboard::internal_only(),
    );
    typed(&mut p, "long passphrase");
    press(&mut p, KeyCode::Enter);
    p.settle();
    assert!(p.run_command("mail.offline", &[], &mut Ctx::new()));
    until(&mut p, "Lunch");
    for query in ["离线needle", "RECIPIENT1230", "missing-word"] {
        ctrl(&mut p, 'f');
        typed(&mut p, query);
        press(&mut p, KeyCode::Enter);
        until(
            &mut p,
            if query == "missing-word" {
                "No cached matches"
            } else {
                "Lunch"
            },
        );
        if query != "missing-word" {
            press(&mut p, KeyCode::Enter);
            // A wide CJK grapheme occupies two buffer cells.
            until(&mut p, "Needle");
            assert!(screen(&mut p).contains('离') && screen(&mut p).contains('线'));
            press(&mut p, KeyCode::Esc);
            press(&mut p, KeyCode::Esc);
        }
    }
    press(&mut p, KeyCode::Esc);
    until(&mut p, "Lunch");
    typed(&mut p, "D");
    until(&mut p, "Clear cached mail");
    press(&mut p, KeyCode::Esc);
    until(&mut p, "Lunch");
    typed(&mut p, "Dy");
    until(&mut p, "Enable encrypted");
    typed(&mut p, "y");
    until(&mut p, "No cached matches");
    for file in std::fs::read_dir(dir.path().join("mail")).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap();
        let plain = String::from_utf8_lossy(&bytes);
        for secret in ["Lunch", "Needle", "recipient1230", "me@example.com"] {
            assert!(!plain.contains(secret));
        }
    }
}

#[test]
fn removed_shortcut_preserves_text_input() {
    let dir = tempfile::tempdir().unwrap();
    let (imap, _) = fake_imap(imap_answers);
    let mut pane = opened_with_account(dir.path(), imap);
    wait(&mut pane, "the inbox", |p| text(p).contains("Lunch"));
    ctrl(&mut pane, 'f');
    assert!(!pane.pane_actions_available());
    assert!(asked(&mut pane, KeyCode::Char('W')).is_empty());
    assert_eq!(
        pane.open_mut().unwrap().boxes[0].search_input.as_deref(),
        Some("W")
    );
    press(&mut pane, KeyCode::Esc);
    let mut ctx = Ctx::new();
    let mut repeat = key(KeyCode::Char('W'));
    repeat.kind = KeyEventKind::Repeat;
    pane.handle_key(repeat, &mut ctx);
    assert!(ctx.take_requests().is_empty());
    assert!(!pane.run_command("mail.web", &[], &mut ctx));
    press(&mut pane, KeyCode::Char('n'));
    assert!(matches!(&pane.state, State::Open(o) if matches!(o.view, View::Compose(_))));
    assert!(!pane.pane_actions_available());
    assert!(asked(&mut pane, KeyCode::Char('W')).is_empty());
    pane.lock_on_purpose();
    assert!(!pane.pane_actions_available());
    assert!(pane.context_menu().is_empty());
    assert!(asked(&mut pane, KeyCode::Char('W')).is_empty());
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

    // Simulate the old composer having been explicitly discarded and a brand new Draft B opened
    // before Draft A's reply returns. The public compose path now protects dirty Draft A.
    let open = pane.open_mut().unwrap();
    let id = open.next_compose_id;
    open.next_compose_id += 1;
    open.view = View::Compose(Box::new(Compose {
        id,
        account: 0,
        form: Form {
            fields: vec![
                FormField::text(TO, Field::line("b@example.com")),
                FormField::text(CC, Field::line("")),
                FormField::text(BCC, Field::line("")),
                FormField::text(SUBJECT, Field::line("Draft B")),
                FormField::text(ATTACHMENTS, Field::paths("")),
                FormField::text(BODY, Field::lines("")),
            ],
            focus: 0,
        },
        attachments: Vec::new(),
        inline_attachments: Vec::new(),
        sending: false,
        ticket: None,
        countdown: None,
        saving_draft: false,
        in_reply_to: None,
        references: Vec::new(),
        back: None,
        local: Default::default(),
        draft_uid: None,
        scroll: 0,
        follow_caret: true,
        page_rows: 1,
    }));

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

#[test]
fn compact_reader_escape_restores_list_and_keeps_delete_confirmation_visible() {
    let (mut pane, _) = marked_mail_pane();
    press(&mut pane, KeyCode::Enter);
    pane.open_mut().unwrap().view = View::Read(Box::new(Reading {
        account: 0,
        folder: "INBOX".into(),
        uid_validity: 9,
        uid: 3,
        raw: Vec::new(),
        message: Box::new(Message {
            text: "body".into(),
            ..Message::default()
        }),
        has_page: false,
        scroll: 0,
        layout: ReadingLayout::default(),
        save: None,
    }));
    pane.region = MailRegion::Content;
    draw_reading(&mut pane, Rect::new(0, 0, 60, 16));
    press(&mut pane, KeyCode::Esc);
    assert_eq!(pane.region, MailRegion::List);
    press(&mut pane, KeyCode::Delete);
    let (screen, _) = draw_reading(&mut pane, Rect::new(0, 0, 60, 16));
    assert!(screen.contains("Delete this message"), "{screen}");
}

#[test]
fn threaded_actions_and_refresh_restore_use_displayed_thread_identity() {
    let (mut pane, log) = marked_mail_pane();
    let b = &mut pane.open_mut().unwrap().boxes[0];
    b.messages = vec![
        Summary {
            uid: 3,
            subject: "Earlier".into(),
            date: 30,
            ..Summary::default()
        },
        Summary {
            uid: 2,
            subject: "Earlier".into(),
            date: 20,
            ..Summary::default()
        },
        Summary {
            uid: 1,
            subject: "Later".into(),
            date: 10,
            ..Summary::default()
        },
    ];
    b.threaded = true;
    b.cursor.selected = 1;
    assert!(pane.run_command("mail.toggle_star", &[], &mut Ctx::new()));
    wait(&mut pane, "thread flag", |_| {
        log.lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("UID STORE 1 "))
    });
    assert!(log
        .lock()
        .unwrap()
        .iter()
        .all(|c| !c.starts_with("UID STORE 2 ")));

    pane.take_reply(
        0,
        Reply::List {
            folder: "INBOX".into(),
            messages: vec![
                Summary {
                    uid: 4,
                    subject: "Earlier".into(),
                    date: 40,
                    ..Summary::default()
                },
                Summary {
                    uid: 3,
                    subject: "Earlier".into(),
                    date: 30,
                    ..Summary::default()
                },
                Summary {
                    uid: 1,
                    subject: "Later".into(),
                    date: 10,
                    ..Summary::default()
                },
            ],
            total: 3,
            uid_validity: 9,
        },
    );
    assert_eq!(pane.open_mut().unwrap().boxes[0].selected().unwrap().uid, 1);
}

#[test]
fn compose_with_only_headers_is_dirty_and_sending_rejects_paste() {
    let (mut pane, _) = marked_mail_pane();
    pane.compose(
        0,
        Draft {
            to: "alice@example.com".into(),
            subject: "Keep".into(),
            ..Draft::default()
        },
        None,
    );
    press(&mut pane, KeyCode::Esc);
    assert!(matches!(
        pane.open_mut().unwrap().confirm,
        Some(Confirm::Discard)
    ));
    pane.open_mut().unwrap().confirm = None;
    let View::Compose(compose) = &mut pane.open_mut().unwrap().view else {
        panic!()
    };
    compose.sending = true;
    let before = compose.form.get(SUBJECT).to_string();
    pane.paste("newer edit");
    let View::Compose(compose) = &pane.open_mut().unwrap().view else {
        panic!()
    };
    assert_eq!(compose.form.get(SUBJECT), before);
}

#[test]
fn locking_an_undo_timer_leaves_a_reviewable_edit_without_an_unknown_send_warning() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(imap_answers);
    let mut pane = opened_with_account(dir.path(), server.server());
    pane.compose(
        0,
        Draft {
            to: "recipient@example.test".into(),
            subject: "private subject".into(),
            ..Default::default()
        },
        None,
    );
    let key = pane.keyring.get().0.unwrap();
    let account = pane.open_mut().unwrap().vault.accounts[0].clone();
    pane.send();
    pane.lock();
    assert!(pane.agent_outcomes.snapshot().is_empty());
    let generation = pane.keyring.unlock(key);
    let service = Worker::shared(
        account,
        pane.path.as_ref().unwrap(),
        &pane.keyring,
        generation,
        false,
    );
    assert_eq!(
        service.local().unwrap().outbox().unwrap()[0].status.phase,
        robotou_mail::outbox::Phase::NeedsReview
    );
}

#[test]
fn locking_retains_ordinary_inflight_send_as_unknown_without_message_content() {
    let (mut pane, _) = marked_mail_pane();
    // A legacy submission has no durable receipt to consult after unlock.
    MailPane::track_mutation(pane.open_mut().unwrap(), 0, "send message");
    pane.lock();
    let records = pane.agent_outcomes.snapshot();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].action_kind, "send message");
    assert_eq!(records[0].account, "me@example.com");
    assert_eq!(records[0].code, crate::agent::MutationOutcomeCode::Unknown);
    let serialized = serde_json::to_string(&records).unwrap();
    assert!(!serialized.contains("private subject"));
    assert!(!serialized.contains("private body"));
    assert!(!serialized.contains("private-recipient"));
}

#[test]
fn long_wrapped_composer_paragraph_pages_by_screen_rows() {
    let (mut pane, _) = marked_mail_pane();
    pane.compose(
        0,
        Draft {
            body: "word ".repeat(300),
            ..Draft::default()
        },
        None,
    );
    if let View::Compose(compose) = &mut pane.open_mut().unwrap().view {
        compose.form.focus = 5;
    }
    let area = Rect::new(0, 0, 60, 16);
    draw_reading(&mut pane, area);
    let before = match &pane.open_mut().unwrap().view {
        View::Compose(c) => c.scroll,
        _ => 0,
    };
    press(&mut pane, KeyCode::PageUp);
    let after = match &pane.open_mut().unwrap().view {
        View::Compose(c) => c.scroll,
        _ => 0,
    };
    assert!(
        after > 0,
        "wrapped paragraph should have a measured scroll range"
    );
    assert_eq!(before - after, 14, "page by the measured inner height");
    draw_reading(&mut pane, area);
    assert_eq!(
        match &pane.open_mut().unwrap().view {
            View::Compose(c) => c.scroll,
            _ => 0,
        },
        after
    );
}

#[test]
fn unknown_send_and_sent_copy_outcomes_are_reported_honestly() {
    let (mut pane, _) = marked_mail_pane();
    pane.compose(
        0,
        Draft {
            to: "alice@example.com".into(),
            body: "keep".into(),
            ..Draft::default()
        },
        None,
    );
    if let View::Compose(compose) = &mut pane.open_mut().unwrap().view {
        compose.sending = true;
    }
    pane.take_reply(
        0,
        Reply::Failed {
            request: Request::Send {
                draft: Draft::default(),
                sent: Some("Sent".into()),
            },
            error: MailError::UnknownOutcome {
                operation: "send message",
                detail: "lost ack".into(),
            },
        },
    );
    assert!(
        text(&pane).contains("may have been sent"),
        "{}",
        text(&pane)
    );
    assert!(!text(&pane).contains("not sent"), "{}", text(&pane));
    assert!(matches!(pane.open_mut().unwrap().view, View::Compose(_)));

    pane.take_reply(
        0,
        Reply::Sent {
            not_kept: Some(MailError::UnknownOutcome {
                operation: "append Sent copy",
                detail: "lost ack".into(),
            }),
        },
    );
    assert!(
        text(&pane).contains("whether a copy was kept in Sent is unknown"),
        "{}",
        text(&pane)
    );
    let retained = pane.agent_outcomes.snapshot();
    let copy = retained.last().expect("retained Sent-copy outcome");
    assert_eq!(copy.code, crate::agent::MutationOutcomeCode::Succeeded);
    assert_eq!(
        copy.copy_outcome,
        Some(crate::agent::MailCopyOutcome::Unknown)
    );
}

#[test]
fn selector_mouse_uses_inner_rows_and_wheel_after_resize() {
    let mut pane = MailPane::reading_for_test("body".into());
    pane.region = MailRegion::List;
    draw_reading(&mut pane, Rect::new(4, 2, 120, 28));
    press(&mut pane, KeyCode::Char('F'));
    let mut ctx = Ctx::new();
    ctx.set_double_click(false);
    for area in [Rect::new(4, 2, 120, 28), Rect::new(4, 2, 70, 18)] {
        draw_reading(&mut pane, area);
        let inner = pane.whole_layout.selector_inner;
        assert!(
            matches!(pane.open_mut().unwrap().view, View::Folders(_, _)),
            "selector missing before click: {inner:?} {area:?}"
        );
        pane.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: inner.x + 2,
                row: inner.y + 2,
                modifiers: KeyModifiers::NONE,
            },
            &mut ctx,
        );
        let selected = match &pane.open_mut().unwrap().view {
            View::Folders(cursor, _) => cursor.selected,
            View::List => panic!(
                "selector closed after click: {inner:?} {area:?}, double={}",
                ctx.double_click()
            ),
            _ => panic!("selector changed after click"),
        };
        assert_eq!(selected, 1, "title row must not offset selector clicks");
        pane.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: inner.x + 2,
                row: inner.y + 2,
                modifiers: KeyModifiers::NONE,
            },
            &mut ctx,
        );
        let selected = match &pane.open_mut().unwrap().view {
            View::Folders(cursor, _) => cursor.selected,
            _ => panic!("selector closed"),
        };
        assert_eq!(selected, 4, "wheel must scroll the selector");
        if area.width == 120 {
            if let View::Folders(cursor, _) = &mut pane.open_mut().unwrap().view {
                cursor.selected = 0;
            }
        }
    }
    let inner = pane.whole_layout.selector_inner;
    ctx.set_double_click(true);
    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: inner.x + 2,
            row: inner.y + 1,
            modifiers: KeyModifiers::NONE,
        },
        &mut ctx,
    );
    assert!(matches!(pane.open_mut().unwrap().view, View::List));
}

#[test]
fn account_confirmation_revalidates_stable_identity() {
    let (mut pane, _) = marked_mail_pane();
    let first = pane.open_mut().unwrap().vault.accounts[0].clone();
    let mut second = first.clone();
    second.address = "second@example.com".into();
    second.login = second.address.clone();
    {
        let open = pane.open_mut().unwrap();
        open.vault.accounts.push(second.clone());
        open.boxes
            .push(Mailbox::open_on(second, "INBOX", false, false));
        open.current = 1;
    }
    press(&mut pane, KeyCode::Char('X'));
    {
        let open = pane.open_mut().unwrap();
        open.vault.accounts.remove(0);
        open.boxes.remove(0);
    }
    press(&mut pane, KeyCode::Char('y'));
    assert!(pane.open_mut().unwrap().vault.accounts.is_empty());
}

mod lock_r2a {
    use super::*;
    use crate::agent::{
        MailAgentConfig, MailAgentSession, MutationOutcomeCode, MutationOutcomeTracker,
    };
    use robotou_otp::{keyring::KeyringClock, PassphraseStore};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Default)]
    struct ManualClock(AtomicU64);

    impl ManualClock {
        fn advance(&self, duration: Duration) {
            self.0
                .fetch_add(duration.as_millis() as u64, Ordering::SeqCst);
        }
    }

    impl KeyringClock for ManualClock {
        fn now(&self) -> Duration {
            Duration::from_millis(self.0.load(Ordering::SeqCst))
        }
    }

    #[derive(Default)]
    struct Remembered(std::sync::Mutex<Option<String>>);

    impl PassphraseStore for Remembered {
        fn load(&self) -> Result<Option<Zeroizing<String>>, String> {
            Ok(self.0.lock().unwrap().clone().map(Zeroizing::new))
        }

        fn save(&self, passphrase: &str) -> Result<(), String> {
            *self.0.lock().unwrap() = Some(passphrase.to_string());
            Ok(())
        }

        fn forget(&self) -> Result<(), String> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
    }

    fn render(pane: &mut MailPane) {
        let area = Rect::new(0, 0, 80, 20);
        let mut buffer = Buffer::empty(area);
        pane.render(area, &mut buffer, true, &mut Vec::new());
    }

    #[test]
    fn terminal_mail_survives_idle_and_manual_otp_lock() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::default());
        let keyring = Keyring::new_with_clock(clock.clone());
        let mut pane = MailPane::with(
            Some(dir.path().join("mail/accounts.json")),
            Cost::MIN,
            Clipboard::internal_only(),
        )
        .sharing(keyring, None);
        for _ in 0..2 {
            typed(&mut pane, "long passphrase");
            press(&mut pane, KeyCode::Enter);
        }
        pane.settle();
        clock.advance(FORMER_TIMEOUT - Duration::from_secs(1));
        pane.tick();
        assert!(matches!(pane.state, State::Open(_)));
        pane.keyring.require_otp_reauthentication();
        clock.advance(Duration::from_secs(3600));
        pane.tick();
        assert!(matches!(pane.state, State::Open(_)));
        pane.lock_on_purpose();
        pane.tick();
        assert!(matches!(pane.state, State::Locked(_)));
    }

    #[test]
    fn mail_stays_open_through_idle_tick_and_render_with_remembered_credential() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::default());
        let keyring = Keyring::new_with_clock(clock.clone());
        let store = Arc::new(Remembered::default());
        store.save("long passphrase").unwrap();
        keyring.set_store(store);
        let mut pane = MailPane::with(
            Some(dir.path().join("mail/accounts.json")),
            Cost::MIN,
            Clipboard::internal_only(),
        )
        .sharing(Arc::clone(&keyring), None);
        typed(&mut pane, "long passphrase");
        press(&mut pane, KeyCode::Enter);
        typed(&mut pane, "long passphrase");
        press(&mut pane, KeyCode::Enter);
        pane.settle();
        assert!(matches!(pane.state, State::Open(_)));

        clock.advance(FORMER_TIMEOUT);
        pane.tick();
        render(&mut pane);
        assert!(matches!(pane.state, State::Open(_)));
        assert!(keyring.get().0.is_some());
    }

    struct MutationBarrierBackend {
        base: TestAgentBackend,
        started: Option<std::sync::mpsc::Sender<()>>,
        release: Option<std::sync::mpsc::Receiver<()>>,
    }

    impl crate::agent::MailBackend for MutationBarrierBackend {
        fn list_accounts(&mut self) -> Result<Vec<crate::agent::MailAccountInfo>, String> {
            self.base.list_accounts()
        }
        fn list_folders(
            &mut self,
            account: &str,
        ) -> Result<Vec<crate::agent::MailFolderInfo>, String> {
            self.base.list_folders(account)
        }
        fn list_messages(
            &mut self,
            account: &str,
            folder: &str,
            limit: u32,
        ) -> Result<crate::agent::MailListPage, String> {
            self.base.list_messages(account, folder, limit)
        }
        fn search_messages(
            &mut self,
            account: &str,
            folder: &str,
            filter: &robotou_mail::SearchFilter,
            limit: u32,
        ) -> Result<crate::agent::MailListPage, String> {
            self.base.search_messages(account, folder, filter, limit)
        }
        fn read_message(
            &mut self,
            account: &str,
            folder: &str,
            uid: u32,
        ) -> Result<crate::agent::MailMessageDetail, String> {
            self.base.read_message(account, folder, uid)
        }
        fn execute_mutation(
            &mut self,
            action: &crate::agent::MailMutation,
        ) -> Result<String, String> {
            self.base.execute_mutation(action)
        }

        fn execute_mutation_outcome(
            &mut self,
            action: &crate::agent::MailMutation,
        ) -> Result<String, crate::agent::MailMutationError> {
            if let Some(started) = self.started.take() {
                started.send(()).unwrap();
            }
            if let Some(release) = self.release.take() {
                release.recv().unwrap();
                return Err(crate::agent::MailMutationError::UnknownOutcome(
                    "synthetic uncertain completion".into(),
                ));
            }
            self.base
                .execute_mutation(action)
                .map_err(crate::agent::MailMutationError::Definite)
        }
    }

    fn bound_panel(
        backend: Arc<Mutex<dyn crate::agent::MailBackend>>,
    ) -> (MailAgentPanel, Arc<Keyring>, MutationOutcomeTracker) {
        let mut session = MailAgentSession::new(MailAgentConfig::from_toml("").unwrap(), backend);
        session.seed_controls_for_test();
        let keyring = Keyring::new();
        let generation = keyring.unlock(Unlocked {
            key: robotou_otp::SealKey::new("production panel generation", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("production panel generation".into()),
        });
        let outcomes = MutationOutcomeTracker::default();
        let panel = MailAgentPanel::with_bound_session(
            session,
            Arc::clone(&keyring),
            generation,
            outcomes.clone(),
        );
        (panel, keyring, outcomes)
    }

    #[test]
    fn production_panel_binding_rejects_queued_mutation_after_lock() {
        let mutations = Arc::new(Mutex::new(Vec::new()));
        let backend: Arc<Mutex<dyn crate::agent::MailBackend>> =
            Arc::new(Mutex::new(MutationBarrierBackend {
                base: TestAgentBackend {
                    mutations: Arc::clone(&mutations),
                },
                started: None,
                release: None,
            }));
        let backend_guard = backend.lock().unwrap();
        let (mut panel, keyring, outcomes) = bound_panel(Arc::clone(&backend));
        let action = panel.session.pending_action().unwrap().id.clone();
        panel.session.approve(&action).unwrap();
        keyring.lock();
        drop(backend_guard);

        wait_panel(&mut panel, &outcomes);
        assert_eq!(
            outcomes.snapshot()[0].code,
            MutationOutcomeCode::DefinitivelyRejected
        );
        assert!(mutations.lock().unwrap().is_empty());
    }

    #[test]
    fn production_panel_binding_retains_started_mutation_outcome_after_lock() {
        let mutations = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let backend: Arc<Mutex<dyn crate::agent::MailBackend>> =
            Arc::new(Mutex::new(MutationBarrierBackend {
                base: TestAgentBackend { mutations },
                started: Some(started_tx),
                release: Some(release_rx),
            }));
        let (mut panel, keyring, outcomes) = bound_panel(backend);
        let action = panel.session.pending_action().unwrap().id.clone();
        panel.session.approve(&action).unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        panel.clear();
        keyring.lock();
        release_tx.send(()).unwrap();

        wait_panel(&mut panel, &outcomes);
        assert_eq!(outcomes.snapshot()[0].code, MutationOutcomeCode::Unknown);
    }

    #[test]
    fn replacement_panel_renders_retained_non_sensitive_outcome_summary() {
        let outcomes = MutationOutcomeTracker::default();
        outcomes.retain_external(
            "move messages",
            "me@example.com",
            MutationOutcomeCode::Unknown,
        );
        outcomes.retain_external_with_copy(
            "send message",
            "me@example.com",
            MutationOutcomeCode::Succeeded,
            Some(crate::agent::MailCopyOutcome::Unknown),
        );
        let backend: Arc<Mutex<dyn crate::agent::MailBackend>> =
            Arc::new(Mutex::new(TestAgentBackend {
                mutations: Arc::new(Mutex::new(Vec::new())),
            }));
        let session = MailAgentSession::new(MailAgentConfig::from_toml("").unwrap(), backend);
        let keyring = Keyring::new();
        let generation = keyring.unlock(Unlocked {
            key: robotou_otp::SealKey::new("replacement outcome", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("replacement outcome".into()),
        });
        let mut panel = MailAgentPanel::with_bound_session(session, keyring, generation, outcomes);
        let area = Rect::new(0, 0, 60, 10);
        let mut buf = Buffer::empty(area);
        panel.render(area, (0, 0), &mut buf, true);
        let shown = buf
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(shown.contains("move messages"), "{shown}");
        assert!(shown.contains("me@example.com"), "{shown}");
        assert!(shown.contains("unknown"), "{shown}");
        assert!(shown.contains("send message"), "{shown}");
        assert!(shown.contains("Sent copy unknown"), "{shown}");
    }

    fn wait_panel(panel: &mut MailAgentPanel, outcomes: &MutationOutcomeTracker) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while outcomes
            .snapshot()
            .first()
            .is_some_and(|record| record.code == MutationOutcomeCode::Pending)
        {
            panel.poll();
            assert!(Instant::now() < deadline, "agent mutation did not settle");
            std::thread::yield_now();
        }
        panel.poll();
    }
}

#[test]
fn shared_contacts_complete_only_the_current_recipient_in_all_fields() {
    use robotou_mail::contacts::Change;
    let dir = tempfile::tempdir().unwrap();
    let imap = robotou_mail::testing::stateful_imap_server(Default::default());
    let mut p = opened_with_account(dir.path(), imap.server());
    let book = p.open_mut().unwrap().boxes[0].worker.contacts().unwrap();
    for local in ["alice", "zara"] {
        book.change(Change::Save {
            address: format!("{local}@example.test"),
            name: "小明".into(),
        })
        .unwrap();
    }
    book.change(Change::Pin {
        address: "zara@example.test".into(),
        pinned: true,
    })
    .unwrap();
    p.compose(0, Draft::default(), None);
    for (focus, label) in [TO, CC, BCC].into_iter().enumerate() {
        let View::Compose(c) = &mut p.open_mut().unwrap().view else {
            panic!()
        };
        c.form.focus = focus;
        p.paste("\"Doe, Jane\" <j@example.test>; 小, last@example.test");
        for _ in ", last@example.test".chars() {
            press(&mut p, KeyCode::Left);
        }
        press(&mut p, KeyCode::Tab);
        let View::Compose(c) = &mut p.open_mut().unwrap().view else {
            panic!()
        };
        assert_eq!(
            c.form.get(label),
            "\"Doe, Jane\" <j@example.test>; zara@example.test, last@example.test"
        );
    }
    p.lock_on_purpose();
    assert!(book.snapshot().is_none());
}

#[test]
fn terminal_contacts_can_manage_learning_and_confirm_forget() {
    let dir = tempfile::tempdir().unwrap();
    let imap = robotou_mail::testing::stateful_imap_server(Default::default());
    let mut p = opened_with_account(dir.path(), imap.server());
    let book = p.open_mut().unwrap().boxes[0].worker.contacts().unwrap();
    assert!(p.run_command("mail.contacts", &[], &mut Ctx::new()));
    assert!(p.contact_view.is_some());
    typed(&mut p, "l");
    assert!(!book.snapshot().unwrap().learning);
    typed(&mut p, "n");
    p.paste("manual@example.test");
    press(&mut p, KeyCode::Enter);
    typed(&mut p, "春天");
    press(&mut p, KeyCode::Enter);
    ctrl(&mut p, 'f');
    typed(&mut p, "春");
    press(&mut p, KeyCode::Enter);
    typed(&mut p, "p");
    assert!(
        book.snapshot()
            .unwrap()
            .matches("春")
            .next()
            .unwrap()
            .pinned
    );
    let area = Rect::new(0, 0, 80, 12);
    let mut buf = Buffer::empty(area);
    p.render(area, &mut buf, true, &mut Vec::new());
    assert!(buf
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect::<String>()
        .contains("manual@example.test"));
    typed(&mut p, "b");
    assert_eq!(book.snapshot().unwrap().matches("春").count(), 0);
    press(&mut p, KeyCode::Delete);
    press(&mut p, KeyCode::Esc);
    assert_eq!(book.snapshot().unwrap().contacts.len(), 1);
    press(&mut p, KeyCode::Delete);
    typed(&mut p, "y");
    assert!(book.snapshot().unwrap().contacts.is_empty());
    typed(&mut p, "L");
    assert!(p.contact_view.is_none() && book.snapshot().is_none());
}

#[test]
fn background_contact_changes_do_not_retarget_tab() {
    use robotou_mail::contacts::Change;
    let dir = tempfile::tempdir().unwrap();
    let imap = robotou_mail::testing::stateful_imap_server(Default::default());
    let mut p = opened_with_account(dir.path(), imap.server());
    let book = p.open_mut().unwrap().boxes[0].worker.contacts().unwrap();
    let save = |local: &str| {
        book.change(Change::Save {
            address: format!("{local}@example.test"),
            name: "Team".into(),
        })
        .unwrap()
    };
    save("alice");
    save("bob");
    p.compose(0, Draft::default(), None);
    typed(&mut p, "Team");
    press(&mut p, KeyCode::Down);
    save("amy");
    press(&mut p, KeyCode::Tab);
    let View::Compose(c) = &p.open_mut().unwrap().view else {
        panic!()
    };
    assert_eq!(c.form.get(TO), "bob@example.test");
}

#[test]
fn local_checkpoints_reopen_as_new_after_restart_and_remove_only_on_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let imap = robotou_mail::testing::stateful_imap_server(Default::default());
    let mut p = opened_with_account(dir.path(), imap.server());
    p.settle();
    p.compose(
        0,
        Draft {
            to: "user@example.test".into(),
            subject: "Private checkpoint".into(),
            body: "body".into(),
            ..Default::default()
        },
        None,
    );
    press(&mut p, KeyCode::F(4));
    let local = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    assert_eq!(local.drafts().unwrap().len(), 1);
    if let View::Compose(c) = &mut p.open_mut().unwrap().view {
        c.form.set(BODY, "Latest checkpoint");
    }
    p.lock_on_purpose();
    assert!(local.drafts().is_none());
    drop(p);
    drop(imap);
    let mut p = MailPane::with(
        Some(dir.path().join("mail/accounts.json")),
        Cost::MIN,
        Clipboard::internal_only(),
    );
    typed(&mut p, "long passphrase");
    press(&mut p, KeyCode::Enter);
    p.settle();
    typed(&mut p, "U");
    press(&mut p, KeyCode::Enter);
    let View::Compose(c) = &p.open_mut().unwrap().view else {
        panic!("recovery did not open")
    };
    assert_eq!(c.form.get(BODY), "Latest checkpoint");
    assert!(c.draft_uid.is_none());
    let local = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    press(&mut p, KeyCode::Esc);
    typed(&mut p, "n");
    assert_eq!(local.drafts().unwrap().len(), 1);
    press(&mut p, KeyCode::Esc);
    typed(&mut p, "y");
    assert!(local.drafts().unwrap().is_empty());
}

#[test]
fn terminal_keeps_the_open_mime_and_exports_from_cache_without_overwriting() {
    use robotou_mail::testing::{message_with_attachments, stateful_imap_server, MockImapState};
    let dir = tempfile::tempdir().unwrap();
    let mut initial = MockImapState::default();
    initial
        .folder_mut("INBOX")
        .unwrap()
        .push(&[], message_with_attachments());
    let imap = stateful_imap_server(initial);
    let mut p = opened_with_account(dir.path(), imap.server());
    wait(&mut p, "message", |p| {
        text(p).contains("Attachment fixture")
    });
    let local = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    let request = |action| {
        local
            .client
            .request(&local.owner, action)
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
    };
    let snapshot = || request(robotou_mail::offline::Action::Search(Default::default()));
    assert!(p.run_command("mail.offline", &[], &mut Ctx::new()));
    // Let the initial read finish and render the opt-in prompt before confirming.
    assert!(!snapshot().enabled);
    p.tick();
    typed(&mut p, "y");
    assert_eq!(snapshot().headers, 1);
    p.tick();
    press(&mut p, KeyCode::Esc);
    press(&mut p, KeyCode::Enter);
    wait(
        &mut p,
        "reader",
        |p| matches!(&p.state,State::Open(o) if matches!(o.view,View::Read(_))),
    );
    typed(&mut p, "P");
    assert!(snapshot().hits[0].complete);
    drop(imap);
    press(&mut p, KeyCode::Esc);
    assert!(p.run_command("mail.offline", &[], &mut Ctx::new()));
    snapshot();
    p.tick();
    press(&mut p, KeyCode::Enter);
    let destination = dir.path().join("local-copy");
    for n in 0..2 {
        typed(&mut p, "2");
        press(&mut p, KeyCode::Home);
        for _ in "report.bin".chars() {
            press(&mut p, KeyCode::Delete);
        }
        p.paste(destination.to_str().unwrap());
        press(&mut p, KeyCode::Enter);
        if n == 0 {
            assert_eq!(std::fs::read(&destination).unwrap(), [0, 1, 2, 3, 4]);
            std::fs::write(&destination, "existing").unwrap();
        }
    }
    assert_eq!(std::fs::read_to_string(destination).unwrap(), "existing");
}

#[test]
fn older_mailbox_acknowledgement_preserves_newer_local_edits() {
    let dir = tempfile::tempdir().unwrap();
    let imap = robotou_mail::testing::stateful_imap_server(Default::default());
    let mut p = opened_with_account(dir.path(), imap.server());
    p.compose(
        0,
        Draft {
            body: "first".into(),
            ..Default::default()
        },
        None,
    );
    let local = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    p.save_draft();
    if let View::Compose(c) = &mut p.open_mut().unwrap().view {
        c.form.set(BODY, "newer");
    }
    p.checkpoint(true);
    p.take_reply(
        0,
        Reply::DraftSaved {
            folder: "Drafts".into(),
            uid_validity: Some(2),
            uid: Some(1),
        },
    );
    let rows = local.drafts().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(local.read(&rows[0].revision).unwrap().body, "newer");
    p.save_draft();
    p.take_reply(
        0,
        Reply::DraftSaved {
            folder: "Drafts".into(),
            uid_validity: Some(2),
            uid: Some(2),
        },
    );
    assert!(local.drafts().unwrap().is_empty());
}

#[test]
fn offline_terminal_cycles_scope_and_restarts_stale_search_pages() {
    use robotou_mail::offline::{Action, Query};
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(imap_answers);
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "inbox", |p| text(p).contains("Lunch"));
    let local = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    let request = |action| {
        local
            .client
            .request(&local.owner, action)
            .recv()
            .unwrap()
            .unwrap()
    };
    request(Action::Enable);
    let fill = |epoch| {
        let reply = Reply::List {
            folder: "INBOX".into(),
            uid_validity: epoch,
            total: 55,
            messages: (1..=55)
                .rev()
                .map(|uid| Summary {
                    uid,
                    subject: format!("Row-{uid:02}"),
                    flagged: uid == 1,
                    ..Default::default()
                })
                .collect(),
        };
        local
            .client
            .observe(&local.owner, &reply)
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
    };
    fill(5);
    let screen = |p: &mut MailPane| {
        request(Action::Page(Query::default()));
        p.tick();
        let area = Rect::new(0, 0, 112, 18);
        let mut buf = Buffer::empty(area);
        p.render(area, &mut buf, true, &mut Vec::new());
        buf.content().iter().map(|c| c.symbol()).collect::<String>()
    };
    assert!(p.run_command("mail.offline", &[], &mut Ctx::new()));
    assert!(screen(&mut p).contains("Row-55"));
    typed(&mut p, "]");
    assert!(screen(&mut p).contains("Row-05"));
    typed(&mut p, "[");
    assert!(screen(&mut p).contains("Row-55"));
    fill(6);
    typed(&mut p, "]");
    assert!(screen(&mut p).contains("Cached mail changed"));
    press(&mut p, KeyCode::F(5));
    assert!(screen(&mut p).contains("Row-55"));
    press(&mut p, KeyCode::Tab);
    assert!(screen(&mut p).contains("INBOX"));
    press(&mut p, KeyCode::Tab);
    assert!(screen(&mut p).contains("All cached accounts"));
    typed(&mut p, "*");
    assert!(screen(&mut p).contains("Row-01"));
    typed(&mut p, "L");
    assert!(!text(&p).contains("Row-01"));
}

#[test]
fn idle_reopens_after_bye_without_ui_ticks_and_publishes_to_the_cache() {
    use robotou_mail::{
        offline::{Action, Query},
        sync::Mode,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let step = AtomicUsize::new(0);
    let server = fake_imap_server(move |command| match command {
        "CAPABILITY" => vec!["* CAPABILITY IMAP4rev1 IDLE".into()],
        "IDLE" if step.fetch_add(1, Ordering::SeqCst) == 0 => {
            vec!["+ waiting\r\n* BYE dropped".into()]
        }
        "IDLE" => vec!["+ waiting".into()],
        c if c.starts_with("SELECT") => vec![
            format!("* {} EXISTS", usize::from(step.load(Ordering::SeqCst) > 0)),
            "* OK [UIDVALIDITY 91] ok".into(),
        ],
        c => imap_answers(c),
    });
    let mut p = opened_with_account(dir.path(), server.server());
    wait(
        &mut p,
        "empty",
        |p| matches!(&p.state,State::Open(o) if o.boxes[0].uid_validity==91),
    );
    let local = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    let read = |action| {
        local
            .client
            .request(&local.owner, action)
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
    };
    read(Action::Enable);
    p.set_live_refresh(true);
    let start = Instant::now();
    let mut lost = false;
    loop {
        let sync = local.sync_snapshot(None).unwrap();
        if sync.mode == Mode::Reconnecting {
            assert!(sync.folder("INBOX").unwrap().unread.is_none());
            lost = true;
        }
        if sync.arrivals == 1 && sync.mode == Mode::Idle {
            assert_eq!(sync.folder("INBOX").unwrap().unread, Some(1));
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(12),
            "monitor failed to reconnect"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(lost);
    assert_eq!(
        read(Action::Page(Query::default())).hits[0].summary.subject,
        "Lunch"
    );
    assert_eq!(
        server
            .log()
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.starts_with("LOGIN"))
            .count(),
        2
    );
    p.tick();
    assert_eq!(p.title(), "Mail (1 unread)");
    assert_eq!(p.arrivals, 1);
    p.lock_on_purpose();
    assert!(local.sync_snapshot(None).is_none());
}

#[test]
fn polling_updates_whole_folder_counts_while_composing() {
    use robotou_mail::testing::{more_than_200_messages, stateful_imap_server};
    let dir = tempfile::tempdir().unwrap();
    let server = stateful_imap_server(more_than_200_messages());
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "full count", |p| p.title() == "Mail (168 unread)");
    assert_eq!(p.launcher_badge(), Some(168));
    p.set_live_refresh(true);
    wait(&mut p, "scheduled", |p| {
        text(p).contains("Scheduled checks")
    });
    p.compose(
        0,
        Draft {
            subject: "Preserved draft".into(),
            ..Default::default()
        },
        None,
    );
    // The changed flag is outside the most recent page.
    server
        .state()
        .lock()
        .unwrap()
        .folder_mut("INBOX")
        .unwrap()
        .messages[0]
        .flags
        .push("\\Seen".into());
    let jobs = p.scheduled_refresh(true, true);
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].recv_timeout(Duration::from_secs(5)), Ok(true));
    wait(&mut p, "unread update", |p| {
        p.title() == "Mail (167 unread)"
    });
    assert!(text(&p).contains("Preserved draft"));
    assert_eq!(p.arrivals, 0);
    assert!(!server
        .log()
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.contains("STORE")));
    p.set_live_refresh(false);
}

#[test]
fn desktop_arrivals_only_open_mail_and_never_select_or_read_a_message() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(imap_answers);
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "inbox", |p| text(p).contains("Lunch"));
    p.set_live_refresh(true);
    p.set_desktop_notifications(true);
    p.desktop.sink = Some(|notice, valid| {
        assert!(valid());
        assert_eq!(notice.body, "New mail received");
        assert_eq!(notice.open, "Open Mail");
        CALLS.fetch_add(1, Ordering::SeqCst);
        desktop::Delivery::Open
    });
    let mut ctx = Ctx::new();
    for ids in [&[50][..], &[50, 49], &[52, 50], &[52, 50]] {
        p.take_reply(
            0,
            Reply::Inbox {
                folder: "INBOX".into(),
                total: ids.len() as u32,
                uid_validity: 12,
                unread: None,
                push: false,
                messages: ids
                    .iter()
                    .map(|&uid| Summary {
                        uid,
                        subject: "Private fixture".into(),
                        ..Default::default()
                    })
                    .collect(),
            },
        );
        if ids[0] == 50 {
            assert_eq!(p.arrivals, 0);
        }
        p.tick_ctx(&mut ctx);
    }
    let mut commands = Vec::new();
    for _ in 0..200 {
        p.tick_ctx(&mut ctx);
        commands.extend(ctx.take_requests().into_iter().filter_map(|r| match r {
            robotou_core::pane::Request::Run { command, args } => Some((command.0, args)),
            _ => None,
        }));
        if !commands.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(commands, vec![("mail.open_tui".into(), Vec::new())]);
    assert!(matches!(p.open_mut().unwrap().view, View::List));
    assert!(!server
        .log()
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.contains("STORE")));
    p.keyring.lock();
    p.announce(1);
    p.tick_ctx(&mut ctx);
    assert!(ctx.take_requests().is_empty());
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
}

#[test]
fn quiet_hours_are_sealed_validated_and_cleared_on_shared_lock() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(imap_answers);
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "inbox", |p| text(p).contains("Lunch"));
    press(&mut p, KeyCode::Char('N'));
    assert!(p.quiet.is_some());
    p.paste("24:00-07:00");
    press(&mut p, KeyCode::Enter);
    assert!(matches!(p.quiet, Some((_, true))));
    press(&mut p, KeyCode::Esc);
    let path = dir.path().join("mail/accounts.json.alerts");
    assert!(!path.exists());
    press(&mut p, KeyCode::Char('N'));
    p.paste("22:00-07:00");
    press(&mut p, KeyCode::Enter);
    assert!(p.quiet.is_none());
    let stored = std::fs::read_to_string(&path).unwrap();
    assert!(stored.starts_with("RTO-ALERTS-1\n") && !stored.contains("22:00"));
    press(&mut p, KeyCode::Char('N'));
    assert_eq!(p.quiet.as_ref().unwrap().0.text.as_str(), "22:00-07:00");
    p.quiet.as_mut().unwrap().0.set("");
    press(&mut p, KeyCode::Enter);
    press(&mut p, KeyCode::Char('N'));
    assert!(p.quiet.as_ref().unwrap().0.text.is_empty());
    press(&mut p, KeyCode::Esc);
    std::fs::write(&path, "invalid record").unwrap();
    press(&mut p, KeyCode::Char('N'));
    assert!(p.quiet.is_none());
    std::fs::write(&path, stored).unwrap();
    press(&mut p, KeyCode::Char('N'));
    p.keyring.lock();
    assert_eq!(p.launcher_badge(), None);
    assert!(!text(&p).contains("22:00"));
    p.tick();
    assert!(p.quiet.is_none());
}

#[test]
fn composer_previews_templates_and_returns_to_the_edit_after_undo() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(imap_answers);
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "inbox", |p| text(p).contains("Lunch"));
    let l = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    l.save_template(None, "Greeting", "New subject", "Hello {{name}}")
        .unwrap();
    p.compose(
        0,
        Draft {
            to: "Alex <a@example.test>".into(),
            cc: "c@example.test".into(),
            subject: "My subject".into(),
            body: "My text".into(),
            ..Default::default()
        },
        None,
    );
    press(&mut p, KeyCode::F(3));
    press(&mut p, KeyCode::Enter);
    assert!(draw_reading(&mut p, Rect::new(0, 0, 106, 30))
        .0
        .contains("Hello Alex"));
    press(&mut p, KeyCode::Char('a'));
    let View::Compose(c) = &p.open_mut().unwrap().view else {
        panic!()
    };
    assert_eq!(c.form.get(SUBJECT), "My subject");
    assert_eq!(c.form.get(BODY), "My text\n\nHello Alex");
    assert_eq!(c.form.get(CC), "c@example.test");
    ctrl_enter(&mut p);
    assert!(text(&p).contains("Undo send"));
    press(&mut p, KeyCode::Char('z'));
    wait(
        &mut p,
        "editable after undo",
        |p| matches!(&p.state,State::Open(o) if matches!(&o.view,View::Compose(c) if !c.sending && c.form.get(SUBJECT)=="My subject")),
    );
    assert_eq!(
        l.outbox().unwrap()[0].status.phase,
        robotou_mail::outbox::Phase::Canceled
    );
    assert!(!l.drafts().unwrap().is_empty());
    press(&mut p, KeyCode::F(3));
    p.keyring.lock();
    p.tick();
    assert!(p.outgoing.is_none());
}

#[test]
fn terminal_schedule_previews_both_offsets_and_edit_cancels_old_authority() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(imap_answers);
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "inbox", |p| text(p).contains("Lunch"));
    let local = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    p.compose(
        0,
        Draft {
            to: "a@example.test".into(),
            subject: "Later".into(),
            ..Default::default()
        },
        None,
    );
    press(&mut p, KeyCode::F(7));
    p.paste("2090-11-05 01:30 America/New_York");
    press(&mut p, KeyCode::Enter);
    let preview = draw_reading(&mut p, Rect::new(0, 0, 108, 28)).0;
    assert!(
        preview.contains("UTC-04:00") && preview.contains("UTC-05:00"),
        "{preview}"
    );
    assert!(local.outbox().unwrap().is_empty());
    press(&mut p, KeyCode::Char('2'));
    let entry = local.outbox().unwrap().remove(0);
    assert_eq!(entry.due.unwrap().offset, "-05:00");
    press(&mut p, KeyCode::Char('B'));
    press(&mut p, KeyCode::F(2));
    assert!(draw_reading(&mut p, Rect::new(0, 0, 108, 28))
        .0
        .replace(" ", "")
        .contains("予約済み"));
    press(&mut p, KeyCode::Char('r'));
    p.paste("2090-12-01 12:00 UTC");
    press(&mut p, KeyCode::Enter);
    press(&mut p, KeyCode::Char('y'));
    assert_eq!(local.outbox().unwrap()[0].revision, 2);
    press(&mut p, KeyCode::Enter);
    assert!(matches!(&p.open_mut().unwrap().view,View::Compose(c) if c.form.get(SUBJECT)=="Later"));
    assert_eq!(
        local.outbox().unwrap()[0].status.phase,
        robotou_mail::outbox::Phase::Canceled
    );
}

#[test]
fn empty_profile_can_export_and_cancel_an_orphan_without_overwriting_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let server = fake_imap_server(imap_answers);
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "inbox", |p| text(p).contains("Lunch"));
    let open = p.open_mut().unwrap();
    let w = &open.boxes[0].worker;
    let local = w.local().unwrap();
    let due = robotou_mail::scheduler::resolve("2090-04-10 09:15", "UTC").remove(0);
    w.schedule(
        &Draft {
            to: "other@example.test".into(),
            subject: "Recoverable".into(),
            ..Default::default()
        },
        None,
        due,
    )
    .unwrap();
    open.vault.accounts.clear();
    open.vault.save().unwrap();
    open.boxes.clear();
    p.scheduler = Default::default();
    p.tick();
    assert!(local.outbox().unwrap()[0].orphan);
    press(&mut p, KeyCode::Char('B'));
    assert!(p.outgoing.is_some());
    let dest = dir.path().join("orphan.eml");
    for _ in 0..2 {
        press(&mut p, KeyCode::Char('e'));
        p.paste(dest.to_str().unwrap());
        press(&mut p, KeyCode::Enter);
        let bytes = std::fs::read_to_string(&dest).unwrap();
        if bytes == "existing" {
            break;
        }
        assert!(bytes.contains("Recoverable"));
        std::fs::write(&dest, "existing").unwrap();
    }
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "existing");
    press(&mut p, KeyCode::Esc);
    press(&mut p, KeyCode::Char('B'));
    press(&mut p, KeyCode::Char('z'));
    assert_eq!(
        local.outbox().unwrap()[0].status.phase,
        robotou_mail::outbox::Phase::Canceled
    );
}

#[test]
fn terminal_unsubscribe_requires_a_review_and_leaves_only_a_local_draft() {
    use robotou_mail::testing::{stateful_imap_server, MockImapState};
    let dir = tempfile::tempdir().unwrap();
    let mut state = MockImapState::default();
    state.folder_mut("INBOX").unwrap().push(
        &[],
        concat!(
            "From: sender@example.test\r\nSubject: MailingList\r\n",
            "Authentication-Results: mx.example.test; dkim=pass\r\n",
            "List-Unsubscribe: <https://list.example.test/secret>, ",
            "<mailto:remove+test@example.test?subject=Stop&body=Please%20stop>\r\n",
            "List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\nHello"
        )
        .as_bytes()
        .to_vec(),
    );
    let server = stateful_imap_server(state);
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "inbox", |p| text(p).contains("MailingList"));
    press(&mut p, KeyCode::Enter);
    wait(
        &mut p,
        "read",
        |p| matches!(&p.state,State::Open(o) if matches!(o.view,View::Read(_))),
    );
    let local = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    press(&mut p, KeyCode::Char('U'));
    let screen = draw_reading(&mut p, Rect::new(0, 0, 104, 24)).0;
    assert!(screen.contains("No verified one-click option"), "{screen}");
    assert!(!screen.contains("secret") && !screen.contains("Review HTTPS request"));
    press(&mut p, KeyCode::Char('h'));
    assert_eq!(draw_reading(&mut p, Rect::new(0, 0, 104, 24)).0, screen);
    let small = Rect::new(0, 0, 42, 8);
    assert!(!draw_reading(&mut p, small).0.contains("Please stop"));
    press(&mut p, KeyCode::PageDown);
    let scrolled = draw_reading(&mut p, small).0;
    assert!(scrolled.contains("Please stop"), "{scrolled}");
    assert!(
        screen.contains("mailto:remove+test@example.test") && screen.contains("Please stop"),
        "{screen}"
    );
    press(&mut p, KeyCode::Esc);
    assert!(local.drafts().unwrap().is_empty());
    press(&mut p, KeyCode::Char('U'));
    press(&mut p, KeyCode::Char('y'));
    let View::Compose(c) = &p.open_mut().unwrap().view else {
        panic!()
    };
    assert_eq!(c.form.get(TO), "remove+test@example.test");
    assert_eq!(c.form.get(SUBJECT), "Stop");
    assert_eq!(c.form.get(BODY), "Please stop");
    assert!(!c.sending);
    assert!(local.outbox().unwrap().is_empty());
    assert!(!server
        .log()
        .lock()
        .unwrap()
        .iter()
        .any(|cmd| cmd.starts_with("UID MOVE") || cmd.starts_with("APPEND")));
}

#[test]
fn terminal_spam_requires_confirmation_and_rechecks_marks() {
    use robotou_mail::testing::{stateful_imap_server, MockFolder, MockImapState};
    let dir = tempfile::tempdir().unwrap();
    let mut state = MockImapState::default();
    state
        .folders
        .push(MockFolder::new("Quarantine", &["\\Junk"], 6));
    for _ in 0..2 {
        state
            .folder_mut("INBOX")
            .unwrap()
            .push(&[], b"Subject: CheckSpam\r\n\r\nBody".to_vec());
    }
    let server = stateful_imap_server(state);
    let mut p = opened_with_account(dir.path(), server.server());
    wait(&mut p, "inbox", |p| text(p).contains("CheckSpam"));
    ctrl(&mut p, 'a');
    assert!(p.run_command("mail.spam", &[], &mut Ctx::new()));
    let preview = draw_reading(&mut p, Rect::new(0, 0, 105, 24)).0;
    assert!(
        preview.contains("Quarantine") && preview.contains("Spam"),
        "{preview}"
    );
    p.open_mut().unwrap().boxes[0].marks.clear();
    press(&mut p, KeyCode::Char('y'));
    press(&mut p, KeyCode::Esc);
    assert_eq!(
        server
            .state()
            .lock()
            .unwrap()
            .folder("INBOX")
            .unwrap()
            .messages
            .len(),
        2
    );
    ctrl(&mut p, 'a');
    assert!(p.run_command("mail.spam", &[], &mut Ctx::new()));
    press(&mut p, KeyCode::Char('y'));
    wait(&mut p, "spam", |p| text(p).contains("2 done"));
    assert_eq!(
        server
            .state()
            .lock()
            .unwrap()
            .folder("Quarantine")
            .unwrap()
            .messages
            .len(),
        2
    );
}

#[test]
fn terminal_calendar_alias_preview_and_undo_use_the_outbox() {
    use robotou_mail::testing::{stateful_imap_server, MockImapState};
    let dir = tempfile::tempdir().unwrap();
    let mut state = MockImapState::default();
    state.folder_mut("INBOX").unwrap().push(&[],concat!(
 "From: host@example.test\r\nSubject: CalendarTest\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\n",
 "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:weekly\r\nDTSTAMP:20260101T180000Z\r\n",
 "DTSTART;VALUE=DATE:20261201\r\nDTEND;VALUE=DATE:20261202\r\nRRULE:FREQ=WEEKLY\r\nSUMMARY:Review\r\n",
 "ORGANIZER:mailto:host@example.test\r\nATTENDEE:mailto:alias@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").as_bytes().to_vec());
    let imap = stateful_imap_server(state);
    let mut p = opened_with_account(dir.path(), imap.server());
    wait(&mut p, "inbox", |p| text(p).contains("CalendarTest"));
    press(&mut p, KeyCode::Enter);
    wait(
        &mut p,
        "read",
        |p| matches!(&p.state,State::Open(o) if matches!(o.view,View::Read(_))),
    );
    let local = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    let screen = |p: &mut MailPane| draw_reading(p, Rect::new(0, 0, 108, 28)).0;
    assert!(screen(&mut p).contains("Calendar invitation"));
    press(&mut p, KeyCode::Char('I'));
    let unbound = screen(&mut p);
    assert!(
        unbound.contains("Use this attendee as my alias") && !unbound.contains("Accept invitation"),
        "{unbound}"
    );
    press(&mut p, KeyCode::Char('a'));
    press(&mut p, KeyCode::Char('y'));
    assert!(local.outbox().unwrap().is_empty());
    press(&mut p, KeyCode::Char('b'));
    press(&mut p, KeyCode::Char('a'));
    let preview = screen(&mut p);
    for key in [
        "Entire series",
        "Ends (exclusive)",
        "host@example.test",
        "alias@example.com",
        "me@example.com",
        "Queue response",
    ] {
        assert!(preview.contains(key), "{key}: {preview}")
    }
    press(&mut p, KeyCode::Esc);
    assert!(local.outbox().unwrap().is_empty());
    for c in ['I', 'b', 't', 'y'] {
        press(&mut p, KeyCode::Char(c));
    }
    let jobs = local.outbox().unwrap();
    assert_eq!(jobs.len(), 1);
    assert!(jobs[0].subject.contains("TENTATIVE"));
    press(&mut p, KeyCode::Char('z'));
    assert_eq!(
        local.outbox().unwrap()[0].status.phase,
        robotou_mail::outbox::Phase::Canceled
    );
}

#[test]
fn terminal_categories_label_change_preview_and_forget_without_sending() {
    use robotou_mail::testing::{stateful_imap_server, MockImapState};
    let dir = tempfile::tempdir().unwrap();
    let mut state = MockImapState::default();
    state.folder_mut("INBOX").unwrap().push(
        &[],
        b"From: coworker@example.test\r\nSubject: ClassifyMe\r\n\r\nMeeting report".to_vec(),
    );
    let imap = stateful_imap_server(state);
    let mut p = opened_with_account(dir.path(), imap.server());
    wait(&mut p, "inbox", |p| text(p).contains("ClassifyMe"));
    assert!(p.run_command("mail.categories", &[], &mut Ctx::new()));
    wait(
        &mut p,
        "read",
        |p| matches!(&p.state,State::Open(o) if matches!(o.view,View::Read(_))),
    );
    let local = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    let screen = |p: &mut MailPane| draw_reading(p, Rect::new(0, 0, 112, 26)).0;
    let key = |p: &mut MailPane, c| {
        press(p, KeyCode::Char(c));
    };
    let first = screen(&mut p);
    assert!(
        first.contains("Bayesian categories") && first.contains("at least two categories"),
        "{first}"
    );
    let click = |p: &mut MailPane, label: &str| {
        let view = draw_reading(p, Rect::new(7, 3, 36, 16)).0;
        let row = view
            .lines()
            .position(|line| line.contains(label))
            .unwrap_or_else(|| panic!("{label}: {view}"));
        p.handle_mouse(robotou_core::list::click_at(row as u16), &mut Ctx::new());
    };
    click(&mut p, "Work");
    assert!(screen(&mut p).contains("Your label · Work"));
    click(&mut p, "Travel");
    assert!(screen(&mut p).contains("Your label · Travel"));
    click(&mut p, "Forget this label");
    assert!(!screen(&mut p).contains("Your label"));
    click(&mut p, "New category");
    p.paste("Discard");
    click(&mut p, "Cancel");
    assert!(!screen(&mut p).contains("Discard"));
    for name in ["Finance", "工作"] {
        click(&mut p, "New category");
        p.paste(name);
        click(&mut p, "Label this message");
        let s = screen(&mut p);
        // Wide glyphs have a trailing buffer cell.
        assert!(
            s.replace(' ', "").contains(&format!("Yourlabel·{name}")),
            "{s}"
        );
    }
    assert!(!screen(&mut p).contains("Finance"));
    key(&mut p, 'r');
    press(&mut p, KeyCode::Enter);
    let trial = screen(&mut p);
    assert!(
        trial.contains("Matches")
            && trial.contains("Would star")
            && trial.contains("Save preview only"),
        "{trial}"
    );
    ctrl(&mut p, 's');
    assert!(screen(&mut p).contains("1 · Category"));
    key(&mut p, ' ');
    assert!(screen(&mut p).contains("Preview paused"));
    key(&mut p, ' ');
    press(&mut p, KeyCode::Enter);
    press(&mut p, KeyCode::F(3));
    press(&mut p, KeyCode::F(5));
    assert!(screen(&mut p).contains("Match any condition"));
    press(&mut p, KeyCode::F(4));
    press(&mut p, KeyCode::F(5));
    press(&mut p, KeyCode::F(3));
    press(&mut p, KeyCode::Tab);
    p.paste("ClassifyMe");
    press(&mut p, KeyCode::Enter);
    let edited = screen(&mut p);
    assert!(
        edited.contains("Replace preview")
            && edited.contains("Match all conditions")
            && edited.contains("Matches"),
        "{edited}"
    );
    ctrl(&mut p, 's');
    let saved = screen(&mut p);
    assert!(
        saved.contains("1 · Match all conditions") && !saved.contains("2 · Category"),
        "{saved}"
    );
    key(&mut p, 'a');
    assert!(screen(&mut p).contains("This will change your mailbox"));
    press(&mut p, KeyCode::Esc);
    assert!(!screen(&mut p).contains("Automatic this session"));
    key(&mut p, 'a');
    key(&mut p, 'y');
    let automatic = screen(&mut p);
    assert!(
        automatic.contains("Automatic this session")
            && automatic.contains("Waiting for the first Inbox sync"),
        "{automatic}"
    );
    key(&mut p, 'A');
    assert!(!screen(&mut p).contains("Automatic this session"));
    key(&mut p, 'h');
    assert!(screen(&mut p).contains("No rule activity yet."));
    press(&mut p, KeyCode::Esc);
    press(&mut p, KeyCode::Esc);
    press(&mut p, KeyCode::Esc);
    assert!(screen(&mut p).replace(' ', "").contains("Yourlabel·工作"));
    assert!(p.run_command("mail.categories", &[], &mut Ctx::new()));
    key(&mut p, 'b');
    assert!(screen(&mut p).contains("Remove from test batch"));
    key(&mut p, 'e');
    // The report is a scrollable overlay above the reader's base lines.
    for _ in 0..200 {
        p.tick();
        if screen(&mut p).contains("Batch preview") {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let report = screen(&mut p);
    assert!(
        report.contains("Matches 1/1")
            && report.contains("0 / 0 / 0 / 1")
            && report.contains("Suggestion accuracy · —"),
        "{report}"
    );
    press(&mut p, KeyCode::Esc);
    key(&mut p, 'r');
    press(&mut p, KeyCode::Enter);
    key(&mut p, 'e');
    for _ in 0..200 {
        p.tick();
        if screen(&mut p).contains("Batch preview") {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let diff = screen(&mut p);
    assert!(
        diff.contains("Saved → Proposed") && diff.contains("— → 1/1"),
        "{diff}"
    );
    press(&mut p, KeyCode::Esc);
    assert!(screen(&mut p).contains("Discard preview"));
    press(&mut p, KeyCode::Esc);
    key(&mut p, 'B');
    assert!(screen(&mut p).contains("Add to test batch"));
    key(&mut p, 'u');
    key(&mut p, 'p');
    assert!(screen(&mut p).contains("Insufficient data"));
    assert!(local.outbox().unwrap().is_empty());
    assert!(!imap
        .log()
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.contains("UID MOVE") || s.contains("Flagged") || s.contains("APPEND")));
}

#[test]
fn reader_category_dropdown_adds_changes_and_deletes_with_clicks() {
    use robotou_mail::testing::{stateful_imap_server, MockImapState};
    let dir = tempfile::tempdir().unwrap();
    let mut state = MockImapState::default();
    state.folder_mut("INBOX").unwrap().push(
        &[],
        b"From: reader@example.test\r\nSubject: DropdownTest\r\n\r\nLocal message".to_vec(),
    );
    let imap = stateful_imap_server(state);
    let mut p = opened_with_account(dir.path(), imap.server());
    wait(&mut p, "inbox", |p| text(p).contains("DropdownTest"));
    press(&mut p, KeyCode::Enter);
    wait(
        &mut p,
        "reader",
        |p| matches!(&p.state,State::Open(o) if matches!(o.view,View::Read(_))),
    );
    let draw = |p: &mut MailPane| draw_reading(p, Rect::new(5, 3, 46, 18)).0;
    let click = |p: &mut MailPane, label: &str| {
        let view = draw(p);
        let (y, line) = view
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(label))
            .unwrap_or_else(|| panic!("{label}: {view}"));
        let mut ev = robotou_core::list::click_at(y as u16);
        ev.column = line[..line.find(label).unwrap()].chars().count() as u16;
        p.handle_mouse(ev, &mut Ctx::new());
    };
    click(&mut p, "▾");
    click(&mut p, "Work");
    assert!(p.outgoing.is_none());
    assert!(draw(&mut p).contains("Your label · Work"));
    click(&mut p, "▾");
    click(&mut p, "New category");
    p.paste("Projects");
    click(&mut p, "Label this message");
    assert!(draw(&mut p).contains("Your label · Projects"));
    click(&mut p, "▾");
    click(&mut p, "×");
    assert!(draw(&mut p).contains("Projects (1)"));
    click(&mut p, "Cancel");
    assert!(draw(&mut p).contains("Projects (1)"));
    click(&mut p, "Delete category");
    click(&mut p, "Delete category");
    assert!(p.outgoing.is_none());
    assert!(!draw(&mut p).contains("Projects"));
    assert!(draw(&mut p).contains("DropdownTest"));
}

#[test]
fn workspace_agent_queues_exact_envelope_with_undo_without_touching_the_composer() {
    use robotou_mail::testing::{stateful_imap_server, MockImapState};
    let dir = tempfile::tempdir().unwrap();
    let imap = stateful_imap_server(MockImapState::default());
    let mut p = opened_with_account(dir.path(), imap.server());
    let local = p.open_mut().unwrap().boxes[0].worker.local().unwrap();
    let mailbox = p.agent_mailbox().unwrap();
    let to = "team@example.test";
    let (from, _, recipients) = mailbox.workspace_envelope(to).unwrap();
    assert_eq!(from, "me@example.com");
    assert_eq!(recipients, [to]);
    assert!(local.outbox().unwrap().is_empty());
    assert!(mailbox.workspace_envelope("bad address").is_none());
    let ticket = mailbox
        .workspace_send(to, "Review", "First line\nSecond line")
        .unwrap();
    let entries = local.outbox().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].subject, "Review");
    assert_eq!(entries[0].status.id, ticket);
    local.undo(&ticket).unwrap();
    assert_eq!(
        local.outbox().unwrap()[0].status.phase,
        robotou_mail::outbox::Phase::Canceled
    );
    assert!(!p.has_dirty_compose());
}

#[test]
fn sticky_mail_account_click_keeps_the_folder_list_open() {
    let mut pane = MailPane::reading_for_test("body".into());
    pane.part = Part::Panel;
    pane.open_mut().unwrap().view = View::List;
    pane.tree.selected = 38;
    let area = Rect::new(4, 7, 36, 6);
    let (text, _) = draw_reading(&mut pane, area);
    assert!(
        text.lines().next().unwrap().contains("fixture@example.com"),
        "{text}"
    );
    assert!(pane.tree.sticky.pinned(0));
    let mut ctx = Ctx::new();
    ctx.set_double_click(true);
    pane.handle_mouse(robotou_core::list::click_at(0), &mut ctx);
    assert_eq!(pane.tree.selected, 0);
    assert!(pane.folded.is_empty());
    assert!(ctx.take_requests().is_empty());
}

#[test]
fn reader_click_opens_the_whole_wrapped_url_once_and_skips_headers() {
    static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let url = "https://example.test/this-is-a-very-long-path/another-segment/end-of-link?q=1";
    let (_dir, mut pane) = reading_pane(&format!("点击 {url}。\nsecond row"));
    pane.open_url = |href| {
        OPENED.lock().unwrap().push(href.to_string());
        true
    };
    let area = Rect::new(7, 4, 45, 20);
    let content = draw_reading(&mut pane, area).0;
    assert!(OPENED.lock().unwrap().is_empty());
    let (y, line) = content
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("end-of"))
        .unwrap_or_else(|| panic!("{content}"));
    let mut click = robotou_core::list::click_at(y as u16);
    click.column = line[..line.find("end-of").unwrap()].chars().count() as u16;
    let mut ctx = Ctx::new();
    pane.handle_mouse(click, &mut ctx);
    ctx.set_double_click(true);
    pane.handle_mouse(click, &mut ctx);
    ctx.set_double_click(false);
    click.row += 1;
    click.column = 1;
    pane.handle_mouse(click, &mut ctx);
    assert_eq!(*OPENED.lock().unwrap(), [url]);
}

#[test]
fn contact_mail_only_prefills_recipient_and_preserves_existing_draft() {
    let mut pane = MailPane::reading_for_test("original".into());
    let mut ctx = Ctx::new();
    for address in ["one@example.org", "two@example.org"] {
        assert!(pane.run_command("personal.contact_mail", &[address.into()], &mut ctx));
        let View::Compose(c) = &pane.open_mut().unwrap().view else {
            panic!("no compose form")
        };
        assert_eq!(c.form.get(TO), "one@example.org");
        assert_eq!(c.form.get(SUBJECT), "");
        assert!(!c.sending);
    }
    assert!(ctx.take_requests().is_empty());
}

#[test]
fn sender_contact_uses_only_the_current_reader_single_from_address() {
    let (_dir, mut pane) = reading_pane("private message text");
    let sender = message::Mailbox {
        name: "Display name".into(),
        address: "sender@example.org".into(),
    };
    let View::Read(r) = &mut pane.open_mut().unwrap().view else {
        panic!()
    };
    r.message.from.push(sender.clone());
    r.message.reply_to.push(message::Mailbox {
        name: String::new(),
        address: "reply@example.net".into(),
    });
    let mut ctx = Ctx::new();
    assert!(pane
        .context_menu()
        .iter()
        .any(|m| m.command.as_str() == "mail.sender_contact"));
    assert!(pane.run_command("mail.sender_contact", &[], &mut ctx));
    assert!(
        matches!(ctx.take_requests().as_slice(),[robotou_core::Request::Run{command,args}] if command.as_str()=="personal.sender_contact" && args==&["sender@example.org"])
    );
    pane.region = MailRegion::List;
    assert!(pane.sender_address().is_none());
    pane.region = MailRegion::Content;
    let View::Read(r) = &mut pane.open_mut().unwrap().view else {
        panic!()
    };
    r.message.from.push(sender);
    assert!(pane.sender_address().is_none());
}

#[test]
fn confirm_category_creates_folder_and_moves_only_displayed_message() {
    use robotou_mail::testing::{stateful_imap_server, MockImapState};
    let dir = tempfile::tempdir().unwrap();
    let mut state = MockImapState::default();
    for name in ["First", "Second"] {
        state.folder_mut("INBOX").unwrap().push(
            &[],
            format!("From: reader@example.test\r\nSubject: {name}\r\n\r\nmessage {name}")
                .into_bytes(),
        );
    }
    let imap = stateful_imap_server(state);
    let mut p = opened_with_account(dir.path(), imap.server());
    wait(&mut p, "inbox", |p| text(p).contains("Second"));
    press(&mut p, KeyCode::Enter);
    wait(
        &mut p,
        "reader",
        |p| matches!(&p.state,State::Open(o) if matches!(o.view,View::Read(_))),
    );
    let click = |p: &mut MailPane, label: &str| {
        let view = draw_reading(p, Rect::new(5, 3, 72, 25)).0;
        let (y, line) = view
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(label))
            .unwrap_or_else(|| panic!("{label}: {view}"));
        let mut ev = robotou_core::list::click_at(y as u16);
        ev.column = robotou_core::cells::width(&line[..line.find(label).unwrap()]) as u16;
        p.handle_mouse(ev, &mut Ctx::new());
    };
    click(&mut p, "▾");
    click(&mut p, "Work");
    click(&mut p, "▾");
    click(&mut p, "Confirm and move");
    wait(&mut p, "category move", |_| {
        imap.state()
            .lock()
            .unwrap()
            .folder("Work")
            .is_some_and(|f| f.messages.len() == 1)
    });
    assert_eq!(
        imap.state()
            .lock()
            .unwrap()
            .folder("INBOX")
            .unwrap()
            .messages
            .len(),
        1
    );
    let log = imap.log();
    let log = log.lock().unwrap();
    assert_eq!(log.iter().filter(|s| s.contains("CREATE ")).count(), 1);
    assert_eq!(log.iter().filter(|s| s.contains("UID MOVE ")).count(), 1);
}

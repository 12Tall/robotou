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

fn gui_available() -> bool {
    true
}

fn web_app_window(_: &str) -> crate::web::LaunchMode {
    crate::web::LaunchMode::AppWindow("test-browser".into())
}

fn web_request(server: &crate::web::MailWebServer, method: &str, path: &str, body: &str) -> String {
    let mut stream = TcpStream::connect(server.addr()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Robotou-Token: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        server.port(),
        server.token(),
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    std::io::Read::read_to_string(&mut stream, &mut response).unwrap();
    response
}

#[test]
fn web_mail_launch_reuses_the_server_and_lock_retains_a_safe_shell() {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    pane.detect_gui = gui_available;
    pane.launch_web = web_app_window;

    assert!(pane.open_web_mail());
    let port = pane.web_server.as_ref().unwrap().port();
    assert!(pane.open_web_mail());
    assert_eq!(pane.web_server.as_ref().unwrap().port(), port);

    pane.lock_on_purpose();
    assert!(pane
        .web_server
        .as_ref()
        .is_some_and(|server| server.is_locked()));
    assert!(pane
        .web_server
        .as_ref()
        .is_some_and(|server| server.is_running()));
    assert!(matches!(pane.state, State::Locked(_)));
}

#[test]
fn web_explicit_lock_invalidates_the_shared_tui_generation() {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    pane.detect_gui = gui_available;
    pane.launch_web = web_app_window;
    assert!(pane.open_web_mail());
    let old_token = pane.web_server.as_ref().unwrap().token().to_string();

    let response = web_request(pane.web_server.as_ref().unwrap(), "POST", "/api/lock", "{}");
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(pane.tick());
    assert!(matches!(pane.state, State::Locked(_)));
    assert_eq!(pane.keyring.recall_state(), Recall::Held);
    assert!(pane
        .web_server
        .as_ref()
        .is_some_and(|server| server.is_locked()));

    typed(&mut pane, "long passphrase");
    press(&mut pane, KeyCode::Enter);
    pane.settle();
    assert!(pane.open_web_mail());
    assert_ne!(pane.web_server.as_ref().unwrap().token(), old_token);
    assert!(!pane.web_server.as_ref().unwrap().is_locked());
}

fn lock_keyring_for_web_restore(keyring: &Arc<Keyring>) {
    keyring.lock();
}

fn pane_with_locked_pending_web_server() -> (
    MailPane,
    String,
    Arc<Mutex<Vec<crate::agent::MailMutation>>>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    pane.detect_gui = gui_available;
    pane.launch_web = web_app_window;
    let mutations = Arc::new(Mutex::new(Vec::new()));
    let backend: Arc<Mutex<dyn crate::agent::MailBackend>> =
        Arc::new(Mutex::new(TestAgentBackend {
            mutations: Arc::clone(&mutations),
        }));
    let mut session = crate::agent::MailAgentSession::new(
        crate::agent::MailAgentConfig::from_toml("").unwrap(),
        Arc::clone(&backend),
    );
    session.seed_controls_for_test();
    let action_id = session.pending_action().unwrap().id.clone();
    let server = crate::web::MailWebServer::start_shared(
        backend,
        Some(session),
        Arc::clone(&pane.keyring),
        pane.seen,
    )
    .unwrap();
    server.lock_session();
    pane.web_server = Some(server);
    (pane, action_id, mutations, dir)
}

#[test]
fn web_restore_interrupted_by_lock_keeps_the_same_approval_for_retry() {
    let (mut pane, action_id, mutations, _dir) = pane_with_locked_pending_web_server();
    let unlocked = pane.keyring.get().0.unwrap();
    pane.before_web_restore = lock_keyring_for_web_restore;
    assert!(!pane.open_web_mail());
    assert_eq!(
        pane.parked_web_agent
            .as_ref()
            .and_then(|agent| agent.pending_action())
            .map(|action| action.id.as_str()),
        Some(action_id.as_str())
    );

    pane.keyring.unlock(unlocked);
    pane.settle();
    pane.before_web_restore = |_| {};
    assert!(pane.open_web_mail());
    assert_eq!(
        pane.web_server.as_ref().unwrap().pending_action_id(),
        Some(action_id)
    );
    assert!(mutations.lock().unwrap().is_empty());
}

#[test]
fn failed_web_start_then_lock_drops_workers_and_keeps_approval_for_retry() {
    let (mut pane, action_id, mutations, _dir) = pane_with_locked_pending_web_server();
    let (imap, _) = fake_imap(|_| Vec::new());
    let (smtp, _) = fake_smtp("PLAIN", true);
    pane.open_mut().unwrap().vault.accounts.push(Account {
        address: "worker@example.com".into(),
        display_name: String::new(),
        login: "worker@example.com".into(),
        imap,
        smtp,
        auth: Auth::Password {
            password: Zeroizing::new("secret".into()),
        },
    });
    let backend_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    pane.web_backend_drop_probe = Some(Arc::clone(&backend_dropped));
    let unlocked = pane.keyring.get().0.unwrap();

    pane.fail_web_start = true;
    assert!(!pane.open_web_mail());
    assert!(backend_dropped.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        pane.parked_web_agent
            .as_ref()
            .and_then(|agent| agent.pending_action())
            .map(|action| action.id.as_str()),
        Some(action_id.as_str())
    );

    pane.lock();
    assert!(!matches!(pane.state, State::Open(_)));
    assert_eq!(
        pane.parked_web_agent
            .as_ref()
            .and_then(|agent| agent.pending_action())
            .map(|action| action.id.as_str()),
        Some(action_id.as_str())
    );
    pane.keyring.unlock(unlocked);
    pane.settle();
    pane.fail_web_start = false;
    pane.web_backend_drop_probe = None;
    assert!(pane.open_web_mail());
    assert_eq!(
        pane.web_server.as_ref().unwrap().pending_action_id(),
        Some(action_id)
    );
    assert!(mutations.lock().unwrap().is_empty());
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
        } else if command.starts_with("UID FETCH 2 ") {
            let raw = b"From: sender2@example.test\r\nSubject: message 2\r\n\r\nbody 2\r\n";
            vec![format!(
                "* 2 FETCH (UID 2 FLAGS () BODY[] {{{}}}\r\n{})",
                raw.len(),
                String::from_utf8_lossy(raw)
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
    let (rendered, _) = draw_reading(&mut pane, Rect::new(7, 4, 60, 16));
    assert!(rendered.contains("3 done, 0 not done"), "{rendered}");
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
    let (rendered, _) = draw_reading(&mut pane, Rect::new(7, 4, 60, 16));
    assert!(rendered.contains("refused unread"), "{rendered}");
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
    press(&mut pane, KeyCode::Char('d'));
    assert!(
        text(&pane).contains("Delete this message from me@example.com?"),
        "{}",
        text(&pane)
    );
    press(&mut pane, KeyCode::Char('y'));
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
    press(&mut pane, KeyCode::Char('d'));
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
fn mouse_selection_does_not_read_but_double_click_does() {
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

    // An interactive Folders request is a FIFO completion boundary for any read accidentally
    // queued by the single click; do not use an immediate negative assertion or a sleep.
    let worker = &pane.open_mut().unwrap().boxes[0].worker;
    assert!(worker.send(Request::Folders));
    wait_for_folders(worker, "single-click completion boundary");
    let after_selection = log.lock().unwrap();
    assert_eq!(
        after_selection
            .iter()
            .filter(|command| command.starts_with("UID FETCH"))
            .count(),
        0,
        "single-click selection must not enqueue a read"
    );
    assert!(
        after_selection
            .iter()
            .all(|command| { !(command.starts_with("UID STORE") && command.contains("\\Seen")) }),
        "single-click selection must not mark a message Seen: {after_selection:?}"
    );
    drop(after_selection);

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
    press(&mut pane, KeyCode::Char('d'));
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

        press(&mut pane, KeyCode::Char('m'));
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

    pane.handle_key(key(KeyCode::Char('d')), &mut Ctx::new());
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
    assert!(text(&p).contains("Delete this message from me@example.com?"));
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
        saving_draft: false,
        in_reply_to: None,
        references: Vec::new(),
        back: None,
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
    for pane in [&mut panel, &mut tab] {
        assert!(pane
            .context_menu()
            .iter()
            .any(|item| item.command.as_str() == "mail.web" && item.key == "W"));
        assert_eq!(asked(pane, KeyCode::Char('W')), ask("mail.web", &[]));
        assert!(pane.web_server.is_none());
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
fn a_message_with_html_is_shown_in_the_browser() {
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
        assert_eq!(
            p.context_menu()
                .iter()
                .any(|i| i.command.as_str() == "mail.page"),
            has_page
        );
        assert!(p.web_server.is_none());
        assert_eq!(asked(&mut p, KeyCode::Char('W')), ask("mail.web", &[]));
        press(&mut p, KeyCode::Char('o'));
        assert!(p.wants_esc(), "the message stays");
        let shown = text(&p);
        if has_page {
            assert!(shown.contains("with pictures from the network"), "{shown}");
            press(&mut p, KeyCode::Char('O'));
            let shown = text(&p);
            assert!(
                shown.contains("without pictures from the network"),
                "{shown}"
            );
            assert!(p.run_command("mail.page", &[], &mut Ctx::new()));
            let shown = text(&p);
            assert!(shown.contains("with pictures from the network"), "{shown}");
        } else {
            assert!(shown.contains("text only"), "{shown}");
        }
    }
    let pages = PAGES.lock().unwrap();
    assert_eq!(pages.len(), 3);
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
fn web_mail_shortcut_is_explicit_and_never_consumes_text_input() {
    let dir = tempfile::tempdir().unwrap();
    let (imap, _) = fake_imap(imap_answers);
    let mut pane = opened_with_account(dir.path(), imap);
    pane.detect_gui = gui_available;
    pane.launch_web = web_app_window;
    wait(&mut pane, "the inbox", |p| text(p).contains("Lunch"));
    assert!(pane.web_server.is_none());
    press(&mut pane, KeyCode::Char('/'));
    assert!(!pane.web_action_available());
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
    assert!(pane.run_command("mail.web", &[], &mut ctx));
    assert!(pane.web_server.as_ref().is_some_and(|s| s.is_running()));
    press(&mut pane, KeyCode::Char('c'));
    assert!(matches!(&pane.state, State::Open(o) if matches!(o.view, View::Compose(_))));
    assert!(!pane.web_action_available());
    assert!(asked(&mut pane, KeyCode::Char('W')).is_empty());
    pane.lock_on_purpose();
    assert!(!pane.web_action_available());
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
fn open_web_mail_never_reuses_locked_or_stopped_server() {
    let dir = tempfile::tempdir().unwrap();
    let mut pane = opened(dir.path());
    pane.detect_gui = || true;
    pane.launch_web = |_| crate::web::LaunchMode::AppWindow("test-browser".into());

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
    assert!(pane.web_server.as_ref().unwrap().is_running());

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
        saving_draft: false,
        in_reply_to: None,
        references: Vec::new(),
        back: None,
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
    press(&mut pane, KeyCode::Char('d'));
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
    press(&mut pane, KeyCode::Char('s'));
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
fn locking_retains_ordinary_inflight_send_as_unknown_without_message_content() {
    let (mut pane, _) = marked_mail_pane();
    pane.compose(
        0,
        Draft {
            to: "private-recipient@example.com".into(),
            subject: "private subject".into(),
            body: "private body".into(),
            ..Draft::default()
        },
        None,
    );
    pane.send();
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
    fn web_activity_survives_the_original_deadline_then_idle_keeps_a_locked_service() {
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
        pane.detect_gui = gui_available;
        pane.launch_web = web_app_window;
        assert!(pane.open_web_mail());
        let state = |pane: &MailPane| {
            let response = web_request(pane.web_server.as_ref().unwrap(), "GET", "/api/state", "");
            assert!(response.starts_with("HTTP/1.1 200"));
            serde_json::from_str::<serde_json::Value>(response.split_once("\r\n\r\n").unwrap().1)
                .unwrap()
        };
        let server = pane.web_server.as_ref().unwrap();
        let addr = server.addr();
        clock.advance(AUTO_LOCK - Duration::from_secs(1));
        let body = serde_json::json!({ "generation": pane.seen }).to_string();
        assert!(web_request(server, "POST", "/api/activity", &body).starts_with("HTTP/1.1 200"));

        clock.advance(AUTO_LOCK - Duration::from_secs(1));
        pane.tick();
        assert!(matches!(pane.state, State::Open(_)));
        assert_eq!(state(&pane)["locked"], false);
        // Reading /state must not extend the shared idle deadline.
        clock.advance(Duration::from_secs(1));
        pane.tick();
        assert!(matches!(pane.state, State::Locked(_)));
        assert_eq!(pane.web_server.as_ref().unwrap().addr(), addr);
        let locked = state(&pane);
        assert_eq!(locked["locked"], true);
        assert_eq!(locked["backend_released"], true);
    }

    #[test]
    fn mail_idle_expiry_stays_locked_through_tick_and_render_with_remembered_credential() {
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

        clock.advance(AUTO_LOCK);
        assert!(pane.tick());
        for _ in 0..20 {
            render(&mut pane);
            pane.tick();
        }
        assert!(matches!(pane.state, State::Locked(_)));
        assert_eq!(keyring.recall_state(), Recall::Idle);
        assert!(keyring.get().0.is_none());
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

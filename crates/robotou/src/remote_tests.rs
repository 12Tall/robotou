//! The host picker, `/ssh` commands and the connection on the status line, with a fake `ssh`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use robotou_remote::{ConnectionState, RunOutput, SshError, Transport};

use crate::app::App;
use crate::modes::Mode;
use crate::ui;

#[cfg(target_os = "linux")]
mod sshd;

const REPORT: &str = "robotou-probe-begin\nos=Linux\narch=x86_64\nhome=/home/deb\nshell=/bin/bash\ngit=/usr/bin/git\nserver=/home/deb/.robotou/bin/robotou\nrobotou-probe-end\n";

/// Answers every run with `answer` and records the destinations.
struct FakeSsh {
    answer: Result<RunOutput, SshError>,
    destinations: Mutex<Vec<String>>,
}

impl Transport for FakeSsh {
    fn run(
        &self,
        destination: &str,
        _remote_command: &str,
        _timeout: Duration,
        _cancel: &AtomicBool,
    ) -> Result<RunOutput, SshError> {
        self.destinations.lock().unwrap().push(destination.into());
        self.answer.clone()
    }
}

fn probe_ok() -> Result<RunOutput, SshError> {
    Ok(RunOutput {
        status: Some(0),
        stdout: REPORT.as_bytes().to_vec(),
        stderr: String::new(),
    })
}

/// An app with one profile, one SSH config alias and a fake `ssh` giving `answer`.
fn app_with(answer: Result<RunOutput, SshError>) -> (App, Arc<FakeSsh>) {
    let mut app = App::new_default();
    let fake = Arc::new(FakeSsh {
        answer,
        destinations: Mutex::new(Vec::new()),
    });
    app.remote.transport = fake.clone();
    app.remote.hosts = robotou_remote::hosts::profiles_from_toml(
        "[[remote.hosts]]\nid='dev'\nname='Dev box'\ndestination='deb@dev'\nroot='/home/deb/p'\n",
    )
    .unwrap();
    app.remote.ssh_aliases = || vec!["deb@dev".into(), "pi".into()];
    (app, fake)
}

static PICKER_ALIAS_READS: AtomicUsize = AtomicUsize::new(0);
static PALETTE_ALIAS_READS: AtomicUsize = AtomicUsize::new(0);

fn counted_picker_aliases() -> Vec<String> {
    PICKER_ALIAS_READS.fetch_add(1, Ordering::SeqCst);
    vec!["alpha".into()]
}

fn counted_palette_aliases() -> Vec<String> {
    PALETTE_ALIAS_READS.fetch_add(1, Ordering::SeqCst);
    vec!["alpha".into()]
}

fn settle(app: &mut App) {
    let start = Instant::now();
    loop {
        app.tick();
        let connecting = app
            .remote
            .connection
            .as_ref()
            .is_some_and(|c| c.state() == &ConnectionState::Connecting);
        if !connecting && !app.remote.opening_workspace() {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no result");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn settle_connection_at(app: &mut App, now: Instant) {
    let start = Instant::now();
    loop {
        let connection = app.remote.connection.as_mut().unwrap();
        connection.poll_at(now);
        if connection.state() != &ConnectionState::Connecting {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no result");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn status_line(app: &mut App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
    terminal.draw(|frame| ui::render(frame, app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    // Remote state stays on row 1; operation results now go to the notification
    // stream. Check its latest full message, not an old card or truncated preview.
    let y = buffer.area.height - 2;
    let row: String = (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol())
        .collect();
    format!("{row}\n{}", message(app))
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn confirm_quit(app: &mut App) {
    app.execute("app.quit", Vec::new()).unwrap();
    assert!(crate::confirm::asked(app).contains("Quit robotou?"));
    press(app, KeyCode::Char('y'));
}

#[cfg(unix)]
fn awkward_names() -> [(&'static str, &'static str); 9] {
    [
        (" leading.txt", "leading.txt"),
        ("trailing.txt ", "trailing.txt"),
        ("say'hi'.txt", "sayhi.txt"),
        ("-dash.txt", "dash.txt"),
        ("--into", "into"),
        ("--marked=1", "marked=1"),
        ("--queue=7", "queue=7"),
        (r"back\slash.txt", "backslash.txt"),
        ("宽字符.txt", "字符.txt"),
    ]
}

#[cfg(unix)]
fn make_awkward_host_files(root: &std::path::Path) {
    for (marked, unmarked) in awkward_names() {
        std::fs::write(root.join(marked), format!("marked: {marked}")).unwrap();
        std::fs::write(root.join(unmarked), format!("unmarked: {unmarked}")).unwrap();
    }
}

#[cfg(unix)]
fn mark_awkward_host_files(app: &mut App, host: &DirFiles) {
    let calls = host.list_calls.load(Ordering::SeqCst);
    let mut ctx = robotou_core::Ctx::new();
    app.panes
        .get_mut(&app.docks.files)
        .unwrap()
        .run_command("files.refresh", &[], &mut ctx);
    app.process_requests(ctx.take_requests());
    wait_until(app, "the awkward host names were not listed", |_| {
        host.list_calls.load(Ordering::SeqCst) > calls
    });
    for _ in 0..10 {
        app.tick();
        std::thread::sleep(Duration::from_millis(1));
    }
    press(app, KeyCode::Home);
    press(app, KeyCode::Down);
    press(app, KeyCode::Left);
    press(app, KeyCode::Home);
    press(app, KeyCode::Down);
    let mut entries: Vec<(String, bool)> = std::fs::read_dir(&host.root)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().to_string_lossy().into_owned(),
                entry.file_type().unwrap().is_dir(),
            )
        })
        .collect();
    entries.sort_by(|(a, a_dir), (b, b_dir)| {
        b_dir
            .cmp(a_dir)
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
            .then_with(|| a.cmp(b))
    });
    let marked: Vec<&str> = awkward_names().into_iter().map(|(name, _)| name).collect();
    for (name, _) in entries {
        press(
            app,
            if marked.contains(&name.as_str()) {
                KeyCode::Char(' ')
            } else {
                KeyCode::Down
            },
        );
    }
    let shown = crate::tests::screen(app);
    assert!(shown.contains("9 marked"), "{shown}");
}

#[test]
fn ssh_connect_shows_the_connection_whatever_has_focus_and_disconnect_clears_it() {
    let (mut app, fake) = app_with(probe_ok());
    app.execute("palette.open", Vec::new()).unwrap();
    for c in "ssh connect deb@dev".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    press(&mut app, KeyCode::Enter);
    settle(&mut app);
    let line = status_line(&mut app);
    assert!(
        line.contains("SSH deb@dev: connected · Linux x86_64 · robotou server · git"),
        "{line}"
    );
    assert_eq!(*fake.destinations.lock().unwrap(), ["deb@dev"]);

    app.execute("panel.toggle_files", Vec::new()).unwrap();
    assert!(status_line(&mut app).contains("SSH deb@dev: connected"));

    app.execute("ssh.disconnect", Vec::new()).unwrap();
    app.tick();
    let line = status_line(&mut app);
    assert!(!line.contains("connected ·"), "{line}");
    assert!(
        line.contains("SSH deb@dev: disconnected"),
        "the notice says so: {line}"
    );
    app.execute("ssh.disconnect", Vec::new()).unwrap();
    assert!(status_line(&mut app).contains("SSH: not connected"));
}

#[test]
fn the_picker_lists_profiles_then_new_aliases_and_connects_the_choice() {
    let (mut app, fake) = app_with(probe_ok());
    app.execute("ssh.connect", Vec::new()).unwrap();
    let Mode::HostPicker(state) = &app.mode else {
        panic!("no picker: {:?}", app.mode);
    };
    let labels: Vec<&str> = state.hosts.iter().map(|h| h.label.as_str()).collect();
    // The alias a profile already uses is not listed twice.
    assert_eq!(
        labels,
        ["Dev box  (deb@dev:/home/deb/p)", "pi  (~/.ssh/config)"]
    );
    press(&mut app, KeyCode::Char('p'));
    press(&mut app, KeyCode::Char('i'));
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.mode, Mode::Normal));
    settle(&mut app);
    assert_eq!(*fake.destinations.lock().unwrap(), ["pi"]);
    assert!(status_line(&mut app).contains("SSH pi: connected"));
}

#[test]
fn the_host_picker_reads_aliases_once_until_it_closes() {
    PICKER_ALIAS_READS.store(0, Ordering::SeqCst);
    let (mut app, _) = app_with(probe_ok());
    app.remote.ssh_aliases = counted_picker_aliases;

    app.execute("ssh.connect", Vec::new()).unwrap();
    type_text(&mut app, "alpha");
    for _ in 0..3 {
        status_line(&mut app);
    }
    assert_eq!(PICKER_ALIAS_READS.load(Ordering::SeqCst), 1);

    press(&mut app, KeyCode::Esc);
    app.execute("ssh.connect", Vec::new()).unwrap();
    assert_eq!(PICKER_ALIAS_READS.load(Ordering::SeqCst), 2);
}

#[test]
fn a_refused_key_asks_for_the_password_and_connects_again() {
    let (mut app, fake) = app_with(Err(SshError::AuthRequired("denied".into())));
    let askpass = Arc::new(robotou_remote::Askpass::new("robotou".into()));
    app.remote.askpass = Some(askpass.clone());
    let wanted = |wrong| robotou_remote::Wanted {
        who: "deb@dev".into(),
        wrong,
        ..Default::default()
    };
    let screen = |app: &mut App| {
        let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
        terminal.draw(|frame| ui::render(frame, app)).unwrap();
        terminal.backend().to_string()
    };

    // A host that takes no password either: nothing is asked.
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    assert!(matches!(app.mode, Mode::Normal), "{:?}", app.mode);

    askpass.want("deb@dev", wanted(false));
    app.tick();
    assert!(screen(&mut app).contains("deb@dev did not take a key"));
    // An empty password is not sent.
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.mode, Mode::Password(_)));
    type_text(&mut app, "s3c");
    app.handle_paste("ret\n");
    let shown = screen(&mut app);
    assert!(shown.contains("> ••••••"), "{shown}");
    assert!(!shown.contains("s3c"), "{shown}");
    assert!(!format!("{:?}", app.mode).contains("s3c"));

    let before = fake.destinations.lock().unwrap().len();
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.mode, Mode::Normal));
    assert!(app.remote.pending_open.is_some(), "the folder still opens");
    settle(&mut app);
    assert!(fake.destinations.lock().unwrap().len() > before);

    // Refused: asked again, and Esc gives up.
    askpass.want("deb@dev", wanted(true));
    app.tick();
    assert!(screen(&mut app).contains("refused that password"));
    press(&mut app, KeyCode::Esc);
    app.tick();
    assert!(matches!(app.mode, Mode::Normal));
    assert!(app.remote.pending_open.is_none());
}

#[test]
fn a_locked_key_asks_for_its_passphrase_or_goes_on_without_it() {
    let (mut app, fake) = app_with(Err(SshError::AuthRequired("denied".into())));
    let askpass = Arc::new(robotou_remote::Askpass::new("robotou".into()));
    app.remote.askpass = Some(askpass.clone());
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    for text in ["open sesame", ""] {
        let wanted = robotou_remote::Wanted {
            who: "/home/deb/.ssh/id_ed25519".into(),
            passphrase: true,
            ..Default::default()
        };
        askpass.want("deb@dev", wanted);
        app.tick();
        let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
        terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
        let shown = terminal.backend().to_string();
        assert!(
            shown.contains("SSH key passphrase") && shown.contains("/home/deb/.ssh/id_ed25519"),
            "{shown}"
        );
        let before = fake.destinations.lock().unwrap().len();
        type_text(&mut app, text);
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.remote.pending_open.is_some(), "the folder still opens");
        settle(&mut app);
        assert!(fake.destinations.lock().unwrap().len() > before);
    }
}

#[test]
fn a_code_goes_to_the_login_that_waits_for_it() {
    let (mut app, fake) = app_with(probe_ok());
    let askpass = Arc::new(robotou_remote::Askpass::new("robotou".into()));
    app.remote.askpass = Some(askpass.clone());
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    let question = "(deb@dev) Verification code: ";
    let before = fake.destinations.lock().unwrap().len();

    let code = askpass.ask_code("deb@dev", question);
    app.tick();
    let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
    terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
    let shown = terminal.backend().to_string();
    assert!(
        shown.contains("deb@dev asks:") && shown.contains("Verification code:"),
        "{shown}"
    );
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.mode, Mode::Password(_)), "no empty code");
    type_text(&mut app, "123456");
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(code.try_recv().unwrap().as_str(), "123456");
    // The login that waits goes on; no other is started.
    assert_eq!(fake.destinations.lock().unwrap().len(), before);

    // Esc refuses, and a popup whose login is over closes by itself.
    let code = askpass.ask_code("deb@dev", question);
    app.tick();
    press(&mut app, KeyCode::Esc);
    assert!(code.recv().is_err());
    app.tick();
    assert!(matches!(app.mode, Mode::Normal));
    let _code = askpass.ask_code("deb@dev", question);
    app.tick();
    assert!(matches!(app.mode, Mode::Password(_)));
    askpass.forget("deb@dev");
    app.tick();
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn a_new_hosts_key_is_shown_and_trusted_only_by_typing_yes() {
    let (mut app, fake) = app_with(Err(SshError::HostKeyUnknown("failed".into())));
    let askpass = Arc::new(robotou_remote::Askpass::new("robotou".into()));
    app.remote.askpass = Some(askpass.clone());
    let key = robotou_remote::NewKey {
        host: "dev (10.0.0.9)".into(),
        kind: "ED25519".into(),
        fingerprint: "SHA256:abc".into(),
    };
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    askpass.ask_about("deb@dev", key.clone());
    app.tick();
    let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
    terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
    let shown = terminal.backend().to_string();
    assert!(
        shown.contains("dev (10.0.0.9)") && shown.contains("SHA256:abc"),
        "{shown}"
    );

    // Enter alone, or anything but yes, trusts nothing.
    let before = fake.destinations.lock().unwrap().len();
    press(&mut app, KeyCode::Enter);
    type_text(&mut app, "y");
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.mode, Mode::HostKey(_)));
    assert_eq!(fake.destinations.lock().unwrap().len(), before);

    type_text(&mut app, "yes");
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.mode, Mode::Normal));
    assert!(app.remote.pending_open.is_some(), "the folder still opens");
    settle(&mut app);
    assert!(fake.destinations.lock().unwrap().len() > before);

    askpass.ask_about("deb@dev", key);
    app.tick();
    press(&mut app, KeyCode::Esc);
    app.tick();
    assert!(matches!(app.mode, Mode::Normal));
    assert!(app.remote.pending_open.is_none());
}

/// The text in the palette, when it is open, without its `>`.
fn cmdline_text(app: &App) -> String {
    match &app.mode {
        Mode::Palette(st) => st.query(),
        other => panic!("no palette: {other:?}"),
    }
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        press(app, KeyCode::Char(c));
    }
}

#[test]
fn choosing_a_host_to_open_asks_for_its_folder_first() {
    let (mut app, fake) = app_with(probe_ok());
    app.execute("remote.open", Vec::new()).unwrap();
    type_text(&mut app, "dev");
    press(&mut app, KeyCode::Enter);
    assert_eq!(cmdline_text(&app), "remote open dev /home/deb/p");
    press(&mut app, KeyCode::Esc);

    app.execute("remote.open", Vec::new()).unwrap();
    type_text(&mut app, "pi");
    press(&mut app, KeyCode::Enter);
    assert_eq!(cmdline_text(&app), "remote open pi ~/");
    assert!(
        fake.destinations.lock().unwrap().is_empty(),
        "nothing connects before the folder is chosen"
    );
}

thread_local! {
    static ASKED_ROOT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Records the root asked for and fails, so no workspace opens.
fn record_root(
    _link: Option<Arc<robotou_remote::HostLink>>,
    root: &str,
) -> Result<Arc<dyn robotou_remote::RemoteFiles>, String> {
    ASKED_ROOT.with(|r| *r.borrow_mut() = Some(root.to_string()));
    Err("recorded".into())
}

#[test]
fn a_typed_destination_opens_and_a_home_relative_folder_is_made_absolute() {
    let (mut app, fake) = app_with(probe_ok());
    app.remote.hosts.clear();
    app.remote.ssh_aliases = Vec::new;
    app.remote.open_files = record_root;
    app.execute("remote.open", Vec::new()).unwrap();
    assert!(matches!(app.mode, Mode::HostPicker(_)), "{:?}", app.mode);
    type_text(&mut app, "me@box");
    let Mode::HostPicker(state) = &app.mode else {
        panic!("no picker");
    };
    assert_eq!(state.rows()[0].label, "⇄ me@box  (as typed)");
    press(&mut app, KeyCode::Enter);
    assert_eq!(cmdline_text(&app), "remote open me@box ~/");
    type_text(&mut app, "src/app/");
    press(&mut app, KeyCode::Enter);
    settle(&mut app);
    assert_eq!(*fake.destinations.lock().unwrap(), ["me@box"]);
    assert_eq!(
        ASKED_ROOT.with(|r| r.borrow().clone()).as_deref(),
        Some("/home/deb/src/app")
    );
}

#[test]
fn host_folders_resolve_against_home() {
    use crate::remote::host_folder;
    assert_eq!(host_folder("", "/home/deb"), "/home/deb");
    assert_eq!(host_folder("~", "/home/deb/"), "/home/deb");
    assert_eq!(host_folder("~/p/", "/home/deb"), "/home/deb/p");
    assert_eq!(host_folder("p", "/home/deb"), "/home/deb/p");
    assert_eq!(host_folder("/srv/x/", "/home/deb"), "/srv/x");
    assert_eq!(host_folder("/", "/home/deb"), "/");
    assert_eq!(host_folder("/.", "/home/deb"), "/");
    assert_eq!(host_folder("./p/./src/.", "/home/deb"), "/home/deb/p/src");
    assert_eq!(host_folder("~/.config", "/home/deb"), "/home/deb/.config");
    assert_eq!(host_folder("\"/a b\"", "/home/deb"), "/a b");
}

#[test]
fn ssh_connect_without_a_host_opens_the_picker_and_esc_closes_it() {
    let (mut app, fake) = app_with(probe_ok());
    app.execute("ssh.connect", Vec::new()).unwrap();
    assert!(matches!(app.mode, Mode::HostPicker(_)));
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.mode, Mode::Normal));
    assert!(fake.destinations.lock().unwrap().is_empty());
}

#[test]
fn with_no_hosts_the_picker_still_opens_for_a_typed_one() {
    let (mut app, _) = app_with(probe_ok());
    app.remote.hosts.clear();
    app.remote.ssh_aliases = Vec::new;
    app.execute("remote.open", Vec::new()).unwrap();
    let Mode::HostPicker(state) = &app.mode else {
        panic!("no picker: {:?}", app.mode);
    };
    assert!(state.rows().is_empty());
    // Enter on nothing does nothing.
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn a_login_problem_says_action_is_needed_and_is_not_retried() {
    let (mut app, fake) = app_with(Err(SshError::HostKeyUnknown(
        "Host key verification failed.".into(),
    )));
    app.execute("ssh.connect", vec!["dev".into()]).unwrap();
    settle(&mut app);
    let line = status_line(&mut app);
    assert!(
        line.contains("SSH dev: action needed: unknown host key"),
        "{line}"
    );
    assert!(!line.contains("retry"));
    assert_eq!(fake.destinations.lock().unwrap().len(), 1);
}

#[test]
fn an_unreachable_host_shows_a_retry_countdown() {
    let (mut app, _) = app_with(Err(SshError::Unreachable("Connection timed out".into())));
    app.execute("ssh.connect", vec!["dev".into()]).unwrap();
    settle(&mut app);
    let line = status_line(&mut app);
    assert!(line.contains("SSH dev: unreachable"), "{line}");
    assert!(line.contains("retry in "), "{line}");
}

#[test]
fn after_the_quick_retries_the_status_says_it_keeps_trying_and_how_to_try_now() {
    let (mut app, fake) = app_with(Err(SshError::Unreachable("Connection timed out".into())));
    app.execute("ssh.connect", vec!["dev".into()]).unwrap();
    settle(&mut app);
    for _ in 0..robotou_core::RECONNECT_TRIES {
        app.remote
            .connection
            .as_mut()
            .unwrap()
            .poll_at(Instant::now() + Duration::from_secs(600));
        settle(&mut app);
    }

    let line = status_line(&mut app);
    assert!(line.contains("still trying"), "{line}");
    assert!(line.contains("next try in "), "{line}");
    assert!(line.contains("ssh connect dev tries now"), "{line}");
    assert_eq!(fake.destinations.lock().unwrap().len(), 4);
}

#[test]
fn slow_retries_do_not_open_password_or_host_key_prompts() {
    let (mut app, _) = app_with(Err(SshError::Unreachable("Connection timed out".into())));
    let askpass = Arc::new(robotou_remote::Askpass::new("robotou".into()));
    app.remote.askpass = Some(askpass.clone());
    app.execute("ssh.connect", vec!["dev".into()]).unwrap();
    settle(&mut app);
    for _ in 0..robotou_core::RECONNECT_TRIES {
        app.remote
            .connection
            .as_mut()
            .unwrap()
            .poll_at(Instant::now() + Duration::from_secs(600));
        settle(&mut app);
    }
    assert!(app.remote.connection.as_ref().unwrap().retrying_slowly());

    let _code = askpass.ask_code("deb@dev", "(deb@dev) Verification code: ");
    app.tick();
    assert!(matches!(app.mode, Mode::Normal));
    askpass.forget("deb@dev");

    askpass.want(
        "deb@dev",
        robotou_remote::Wanted {
            who: "deb@dev".into(),
            ..Default::default()
        },
    );
    app.tick();
    assert!(matches!(app.mode, Mode::Normal));
    askpass.forget("deb@dev");

    askpass.ask_about(
        "deb@dev",
        robotou_remote::NewKey {
            host: "dev".into(),
            kind: "ED25519".into(),
            fingerprint: "SHA256:abc".into(),
        },
    );
    app.tick();
    assert!(matches!(app.mode, Mode::Normal));
    askpass.forget("deb@dev");
}

#[test]
fn quitting_stops_a_pending_reconnect() {
    let (mut app, fake) = app_with(Err(SshError::Unreachable("Connection timed out".into())));
    app.execute("ssh.connect", vec!["dev".into()]).unwrap();
    settle(&mut app);
    confirm_quit(&mut app);
    assert!(app.quit);

    app.remote
        .connection
        .as_mut()
        .unwrap()
        .poll_at(Instant::now() + Duration::from_secs(3600));
    assert_eq!(fake.destinations.lock().unwrap().len(), 1);
}

#[test]
fn a_forward_without_a_workspace_uses_the_replacement_connection() {
    use robotou_remote::server_files::Link;
    use std::io::{Read, Write};

    let (_old_run, old) = crate::agent_remote::server_for_tests();
    let (old_client, _) = old.client().unwrap();
    let (_fresh_run, fresh) = crate::agent_remote::server_for_tests();
    let (fresh_client, _) = fresh.client().unwrap();
    let clients = Mutex::new(std::collections::VecDeque::from([
        old_client.clone(),
        fresh_client.clone(),
    ]));
    let shared = Arc::new(robotou_remote::HostLink::new(move || {
        clients
            .lock()
            .unwrap()
            .pop_front()
            .map(Link::client)
            .ok_or_else(|| std::io::Error::other("extra login"))
    }));
    let links = Mutex::new(std::collections::VecDeque::from([
        shared,
        Arc::clone(&fresh),
    ]));
    let (mut app, _) = app_with(probe_ok());
    app.remote.linker = Some(Arc::new(move |_, _, _| {
        Ok(links.lock().unwrap().pop_front())
    }));
    app.execute("ssh.connect", vec!["dev".into()]).unwrap();
    settle(&mut app);
    assert!(app.remote.workspace.is_none());

    let remote = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let remote_port = remote.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in remote.incoming().take(2) {
            let _ = stream.unwrap().write_all(b"ready");
        }
    });
    let local = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let local_port = local.local_addr().unwrap().port();
    app.forward_rule(
        robotou_remote::forward::ForwardRule {
            local: local_port,
            host: "127.0.0.1".into(),
            remote: remote_port,
        },
        Some(local),
    );
    let read_banner = || -> std::io::Result<[u8; 5]> {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", local_port))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut bytes = [0; 5];
        stream.read_exact(&mut bytes)?;
        Ok(bytes)
    };
    assert_eq!(read_banner().unwrap(), *b"ready");

    old_client.stop().unwrap();
    let start = Instant::now();
    while !old_client.is_closed() {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(1));
    }
    app.poll_remote();
    settle(&mut app);
    assert!(matches!(
        app.remote.connection.as_ref().unwrap().state(),
        ConnectionState::Connected(_)
    ));
    let after = read_banner();
    fresh_client.stop().unwrap();
    assert_eq!(
        after.expect("forward stayed on the dead connection"),
        *b"ready"
    );
}

#[test]
fn ssh_status_reports_the_connection() {
    let (mut app, _) = app_with(probe_ok());
    app.execute("ssh.status", Vec::new()).unwrap();
    assert!(status_line(&mut app).contains("SSH: not connected"));
}

/// `slow` answers only once released and records whether it was told to stop; other hosts answer
/// at once. Every answer names the host that gave it.
struct TwoHosts {
    slow: &'static str,
    release: Mutex<bool>,
    released: std::sync::Condvar,
    slow_cancelled: AtomicBool,
    slow_done: AtomicBool,
}

impl Transport for TwoHosts {
    fn run(
        &self,
        destination: &str,
        _remote_command: &str,
        _timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<RunOutput, SshError> {
        if destination == self.slow {
            let mut go = self.release.lock().unwrap();
            while !*go {
                go = self.released.wait(go).unwrap();
            }
            self.slow_cancelled
                .store(cancel.load(Ordering::SeqCst), Ordering::SeqCst);
        }
        let report = REPORT.replace(
            "robotou-probe-begin\n",
            &format!("robotou-probe-begin\nhostname={destination}\n"),
        );
        if destination == self.slow {
            self.slow_done.store(true, Ordering::SeqCst);
        }
        Ok(RunOutput {
            status: Some(0),
            stdout: report.into_bytes(),
            stderr: String::new(),
        })
    }
}

#[test]
fn switching_hosts_mid_login_shows_only_the_new_host() {
    let mut app = App::new_default();
    let fake = Arc::new(TwoHosts {
        slow: "alpha",
        release: Mutex::new(false),
        released: std::sync::Condvar::new(),
        slow_cancelled: AtomicBool::new(false),
        slow_done: AtomicBool::new(false),
    });
    app.remote.transport = fake.clone();
    app.execute("ssh.connect", vec!["alpha".into()]).unwrap();
    app.tick();
    assert!(status_line(&mut app).contains("SSH alpha: connecting"));

    app.execute("ssh.connect", vec!["beta".into()]).unwrap();
    settle(&mut app);
    let Some(ConnectionState::Connected(caps)) = app.remote.connection.as_ref().map(|c| c.state())
    else {
        panic!("beta did not connect");
    };
    assert_eq!(caps.hostname, "beta");

    // alpha's login finishes late; it was told to stop, and its answer changes nothing.
    *fake.release.lock().unwrap() = true;
    fake.released.notify_all();
    let start = Instant::now();
    while !fake.slow_done.load(Ordering::SeqCst) {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        fake.slow_cancelled.load(Ordering::SeqCst),
        "alpha was not cancelled"
    );
    for _ in 0..5 {
        app.tick();
        std::thread::sleep(Duration::from_millis(5));
    }
    let line = status_line(&mut app);
    assert!(line.contains("SSH beta: connected"), "{line}");
    assert!(!line.contains("alpha"), "{line}");
    assert_eq!(
        app.remote.connection.as_ref().unwrap().destination(),
        "beta"
    );
}

/// A host's files kept in a local directory: what `RemoteBackend` gives, without SFTP. Every
/// file's time is 7, so only size and contents tell versions apart.
struct DirFiles {
    root: PathBuf,
    fetches: Mutex<Vec<String>>,
    /// While set, listing the workspace root waits for the test.
    hold_lists: AtomicBool,
    /// Whether a held root listing reached its wait.
    list_started: AtomicBool,
    /// Root listings started, including ones retried on a successor connection.
    list_calls: AtomicUsize,
    /// While set, saving fails as if the host were unreachable.
    offline: AtomicBool,
    /// Whether this host has a server that can search its files.
    can_search: AtomicBool,
    /// A save has observed that failure, before the UI necessarily has.
    store_failed: AtomicBool,
    /// The number of writes asked of the host.
    stores: AtomicUsize,
    /// Makes one completed write answer as a lost connection.
    lose_store_reply: AtomicBool,
    /// While set, a save waits before it looks at the host's file.
    hold_saves: AtomicBool,
    /// While set, a save that changed the host waits before answering.
    hold_save_replies: AtomicBool,
    /// Whether a save reached the host backend after reading its local source.
    store_started: AtomicBool,
    /// While set, a move waits before changing the host.
    hold_moves: AtomicBool,
    /// While set, a move that changed the host waits before answering.
    hold_move_replies: AtomicBool,
    /// Makes a completed move answer as a lost connection.
    lose_move_reply: AtomicBool,
    /// A fetch of this path waits before reading the host's bytes.
    hold_fetch_before_read: Mutex<Option<String>>,
    /// While set, a fetch waits after reading the host's bytes.
    hold_fetches: AtomicBool,
    /// Whether a held fetch has reached its wait.
    fetch_started: AtomicBool,
    /// While set, a delete waits before changing the host.
    hold_removes: AtomicBool,
    /// Makes a delete fail after its wait.
    fail_removes: AtomicBool,
    /// Makes a delete report that its connection was lost.
    lose_removes: AtomicBool,
    /// Whether a held delete has reached its wait.
    remove_started: AtomicBool,
    /// The host's robotou server, when the test has one.
    link: Mutex<Option<Arc<robotou_remote::HostLink>>>,
    /// Whether this fake advertises the confined folder-transfer protocol.
    scoped_available: AtomicBool,
}

impl robotou_core::workspace_fs::FileSystemBackend for DirFiles {
    fn list_dir(
        &self,
        dir: &robotou_core::workspace_fs::RelPath,
    ) -> std::io::Result<Vec<robotou_core::workspace_fs::DirEntry>> {
        if dir.as_str().is_empty() {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            if self.hold_lists.load(Ordering::SeqCst) {
                self.list_started.store(true, Ordering::SeqCst);
                while self.hold_lists.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        robotou_core::workspace_fs::LocalBackend::new(&self.root).list_dir(dir)
    }

    fn list_dir_all(
        &self,
        dir: &robotou_core::workspace_fs::RelPath,
    ) -> std::io::Result<Vec<robotou_core::workspace_fs::DirEntry>> {
        if self.offline.load(Ordering::SeqCst) {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        robotou_core::workspace_fs::LocalBackend::new(&self.root).list_dir_all(dir)
    }

    fn list_files(&self, cap: usize) -> std::io::Result<Vec<robotou_core::workspace_fs::RelPath>> {
        robotou_core::workspace_fs::LocalBackend::new(&self.root).list_files(cap)
    }

    fn create_dir(&self, path: &robotou_core::workspace_fs::RelPath) -> std::io::Result<()> {
        robotou_core::workspace_fs::LocalBackend::new(&self.root).create_dir(path)
    }

    fn remove(&self, path: &robotou_core::workspace_fs::RelPath) -> std::io::Result<()> {
        if self.hold_removes.load(Ordering::SeqCst) {
            self.remove_started.store(true, Ordering::SeqCst);
            while self.hold_removes.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        if self.fail_removes.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "delete refused by the test host",
            ));
        }
        if self.lose_removes.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "the test host connection was lost",
            ));
        }
        robotou_core::workspace_fs::LocalBackend::new(&self.root).remove(path)
    }

    fn rename(
        &self,
        from: &robotou_core::workspace_fs::RelPath,
        to: &robotou_core::workspace_fs::RelPath,
    ) -> std::io::Result<()> {
        while self.hold_moves.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let result = robotou_core::workspace_fs::LocalBackend::new(&self.root).rename(from, to);
        while self.hold_move_replies.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        if result.is_ok() && self.lose_move_reply.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "the move reply was lost",
            ));
        }
        result
    }
}

impl robotou_remote::RemoteFiles for DirFiles {
    fn check_inside(
        &self,
        path: &robotou_core::workspace_fs::RelPath,
        writing: bool,
    ) -> std::io::Result<()> {
        if self.offline.load(Ordering::SeqCst) {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        let root = self.root.canonicalize()?;
        robotou_core::workspace_fs::check_inside(
            &root,
            &path.to_local(&root),
            path.as_str(),
            writing,
        )
    }

    fn host_link(&self) -> Option<Arc<robotou_remote::HostLink>> {
        self.link.lock().unwrap().clone()
    }

    fn scoped_capabilities(
        &self,
    ) -> Result<robotou_remote::ScopedCapabilities, robotou_remote::ScopedError> {
        if !self.scoped_available.load(Ordering::SeqCst) {
            return Err(fake_host_too_old());
        }
        Ok(robotou_remote::ScopedCapabilities {
            platform: if cfg!(windows) {
                robotou_core::scoped_fs::EndpointPlatform::Windows
            } else {
                robotou_core::scoped_fs::EndpointPlatform::Unix
            },
            available: true,
        })
    }

    fn scoped_list(
        &self,
        dir: &robotou_core::scoped_fs::ScopedPath,
        cap: usize,
    ) -> Result<robotou_remote::ScopedListing, robotou_remote::ScopedError> {
        let listed = fake_scoped_root(self)?
            .list_detailed(dir, cap)
            .map_err(fake_scoped_error)?;
        let items = listed
            .items
            .into_iter()
            .map(|item| match item {
                robotou_core::scoped_fs::ScopedListItem::Entry(entry)
                    if entry.name.eq_ignore_ascii_case(".git") =>
                {
                    robotou_remote::ScopedListItem::Issue {
                        name: Some(entry.name),
                        kind: robotou_remote::ScopedIssueKind::Excluded,
                        message: ".git is excluded from transfers".into(),
                    }
                }
                robotou_core::scoped_fs::ScopedListItem::Entry(entry) => {
                    robotou_remote::ScopedListItem::Entry {
                        name: entry.name,
                        metadata: fake_scoped_metadata(entry.metadata),
                    }
                }
                robotou_core::scoped_fs::ScopedListItem::Error {
                    name,
                    kind,
                    message,
                } => robotou_remote::ScopedListItem::Issue {
                    name,
                    kind: match kind {
                        robotou_core::scoped_fs::ScopedEntryErrorKind::InvalidName => {
                            robotou_remote::ScopedIssueKind::InvalidName
                        }
                        robotou_core::scoped_fs::ScopedEntryErrorKind::PermissionDenied => {
                            robotou_remote::ScopedIssueKind::PermissionDenied
                        }
                        robotou_core::scoped_fs::ScopedEntryErrorKind::Io => {
                            robotou_remote::ScopedIssueKind::Io
                        }
                    },
                    message,
                },
            })
            .collect();
        Ok(robotou_remote::ScopedListing {
            items,
            complete: listed.complete,
        })
    }

    fn scoped_stat(
        &self,
        path: &robotou_core::scoped_fs::ScopedPath,
    ) -> Result<Option<robotou_remote::ScopedMetadata>, robotou_remote::ScopedError> {
        let root = fake_scoped_root(self)?;
        match root.metadata_no_follow(path) {
            Ok(metadata) => {
                let mut metadata = fake_scoped_metadata(metadata);
                metadata.actual_name = root.existing_name(path).ok();
                Ok(Some(metadata))
            }
            Err(robotou_core::scoped_fs::ScopedFsError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                Ok(None)
            }
            Err(error) => Err(fake_scoped_error(error)),
        }
    }

    fn scoped_fetch(
        &self,
        path: &robotou_core::scoped_fs::ScopedPath,
        limit: u64,
    ) -> Result<robotou_remote::Fetched, robotou_remote::ScopedError> {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let read = fake_scoped_root(self)?
            .read_stable(path, limit)
            .map_err(fake_scoped_error)?;
        Ok(robotou_remote::Fetched {
            data: read.bytes,
            version: robotou_remote::Version {
                size: read.version.size,
                mtime: read.version.modified,
                hash: read.version.hash,
            },
        })
    }

    fn scoped_create_dir(
        &self,
        path: &robotou_core::scoped_fs::ScopedPath,
    ) -> Result<robotou_remote::ScopedMkdir, robotou_remote::ScopedError> {
        let created = fake_scoped_root(self)?
            .create_dir(path)
            .map_err(fake_scoped_error)?;
        Ok(robotou_remote::ScopedMkdir { created })
    }

    fn scoped_store(
        &self,
        path: &robotou_core::scoped_fs::ScopedPath,
        data: &[u8],
        base: robotou_remote::Base,
    ) -> Result<robotou_remote::Version, robotou_remote::ScopedError> {
        use robotou_core::scoped_fs::{CheckedCommitBase, CheckedCommitError, ScopedFileVersion};
        use std::io::Write as _;

        let root = fake_scoped_root(self)?;
        let mut staging = root.open_sibling_staging(path).map_err(fake_scoped_error)?;
        staging
            .file_mut()
            .write_all(data)
            .map_err(robotou_remote::ScopedError::Io)?;
        staging
            .file()
            .sync_all()
            .map_err(robotou_remote::ScopedError::Io)?;
        let base = match base {
            robotou_remote::Base::New => CheckedCommitBase::New,
            robotou_remote::Base::Any => CheckedCommitBase::Any,
            robotou_remote::Base::Version(version) => {
                CheckedCommitBase::Version(ScopedFileVersion {
                    size: version.size,
                    modified: version.mtime,
                    hash: version.hash,
                })
            }
        };
        match staging.commit_checked(base, robotou_server::scoped_files::MAX_SCOPED_FILE as usize) {
            Ok(version) => Ok(robotou_remote::Version {
                size: version.size,
                mtime: version.modified,
                hash: version.hash,
            }),
            Err(CheckedCommitError::Conflict) => Err(robotou_remote::ScopedError::Conflict(
                "destination changed".into(),
            )),
            Err(CheckedCommitError::AdmissionDenied) => {
                Err(robotou_remote::ScopedError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "publication admission was denied",
                )))
            }
            Err(CheckedCommitError::Fs(error)) => Err(fake_scoped_error(error)),
        }
    }

    fn fetch(
        &self,
        path: &robotou_core::workspace_fs::RelPath,
        limit: u64,
    ) -> std::io::Result<robotou_remote::Fetched> {
        self.fetches.lock().unwrap().push(path.as_str().to_string());
        if self.offline.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "sftp channel closed: connection lost",
            ));
        }
        while self.hold_fetch_before_read.lock().unwrap().as_deref() == Some(path.as_str()) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let data = std::fs::read(path.to_local(&self.root))?;
        assert!(data.len() as u64 <= limit);
        if self.hold_fetches.load(Ordering::SeqCst) {
            self.fetch_started.store(true, Ordering::SeqCst);
            while self.hold_fetches.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(robotou_remote::Fetched {
            version: robotou_remote::Version::of(&data, Some(7)),
            data,
        })
    }

    fn store(
        &self,
        path: &robotou_core::workspace_fs::RelPath,
        data: &[u8],
        base: robotou_remote::Base,
    ) -> Result<robotou_remote::Version, robotou_remote::StoreError> {
        use robotou_remote::{Base, StoreError, Version};
        self.stores.fetch_add(1, Ordering::SeqCst);
        if self.offline.load(Ordering::SeqCst) {
            self.store_failed.store(true, Ordering::SeqCst);
            return Err(StoreError::Failed(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "sftp channel closed: connection lost",
            )));
        }
        self.store_started.store(true, Ordering::SeqCst);
        while self.hold_saves.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        if self.offline.load(Ordering::SeqCst) {
            self.store_failed.store(true, Ordering::SeqCst);
            return Err(StoreError::Failed(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "sftp channel closed: connection lost",
            )));
        }
        let file = path.to_local(&self.root);
        let current = std::fs::read(&file).ok();
        let fine = match (base, &current) {
            (Base::Any, _) | (Base::New, None) => true,
            (Base::Version(v), Some(now)) => Version::of(now, Some(7)) == v,
            _ => false,
        };
        if !fine && current.as_deref() != Some(data) {
            return Err(StoreError::Conflict(
                "it changed on the host since it was opened".into(),
            ));
        }
        std::fs::write(&file, data).map_err(StoreError::Failed)?;
        while self.hold_save_replies.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        if self.lose_store_reply.swap(false, Ordering::SeqCst) {
            return Err(StoreError::Failed(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "the write reply was lost",
            )));
        }
        Ok(Version::of(data, Some(7)))
    }

    fn search(
        &self,
        dir: &robotou_core::workspace_fs::RelPath,
        pattern: &str,
        max: usize,
    ) -> Option<std::io::Result<String>> {
        if !self.can_search.load(Ordering::SeqCst) {
            return None;
        }
        let folder = dir.to_local(&self.root);
        Some(
            robotou_core::text_search::search(&self.root, pattern, &folder, max)
                .map_err(std::io::Error::other),
        )
    }
}

std::thread_local! {
    /// The host the next workspace opened on this thread reads.
    static HOST: std::cell::RefCell<Option<Arc<DirFiles>>> = const { std::cell::RefCell::new(None) };
}

/// A fresh host with `src/main.rs` and `README.md`, used by this thread's next workspace.
fn new_host(name: &str) -> Arc<DirFiles> {
    let root = scratch(&format!("host-{name}"));
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(root.join("README.md"), "remote readme\n").unwrap();
    let host = Arc::new(dir_files(root));
    HOST.with(|h| *h.borrow_mut() = Some(host.clone()));
    host
}

/// A link to a host's server that never connects: for tests that need the workspace to have
/// one but do not reach the server through it.
fn unreachable_link() -> Arc<robotou_remote::HostLink> {
    Arc::new(robotou_remote::HostLink::new(|| {
        Err(std::io::Error::other("no server in this test"))
    }))
}

fn open_host_files(
    _link: Option<Arc<robotou_remote::HostLink>>,
    root: &str,
) -> Result<Arc<dyn robotou_remote::RemoteFiles>, String> {
    assert_eq!(root, "/home/deb/p", "the profile's root is opened");
    let host = HOST
        .with(|h| h.borrow().clone())
        .expect("call new_host first");
    Ok(host)
}

fn open_host_files_on_connection(
    link: Option<Arc<robotou_remote::HostLink>>,
    root: &str,
) -> Result<Arc<dyn robotou_remote::RemoteFiles>, String> {
    assert_eq!(root, "/home/deb/p", "the profile's root is opened");
    let host = HOST
        .with(|h| h.borrow().clone())
        .expect("call new_host first");
    *host.link.lock().unwrap() = link;
    Ok(host)
}

fn open_host_files_at_any_root(
    _link: Option<Arc<robotou_remote::HostLink>>,
    _root: &str,
) -> Result<Arc<dyn robotou_remote::RemoteFiles>, String> {
    Ok(HOST
        .with(|host| host.borrow().clone())
        .expect("call new_host first"))
}

fn start_with_direct_remote_operand(
    session: &str,
    fresh: bool,
    target: &str,
    root: &str,
    cache: PathBuf,
) -> (App, Arc<FakeSsh>) {
    let (configured, fake) = app_with(probe_ok());
    let hosts = configured.remote.hosts;
    let transport = configured.remote.transport;
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(session).unwrap();
    let mut app =
        crate::persist::start_without_reopen_for_test(session, fresh, Some(lock), move |app| {
            app.remote.hosts = hosts;
            app.remote.transport = transport;
            app.remote.open_files = open_host_files_at_any_root;
            app.remote.cache_base = Some(cache);
            app.remote.deploy.auto = crate::update::ServerUpdates::Never;
        });
    assert!(app.remote_open_at(target, Some(root.into())));
    settle(&mut app);
    (app, fake)
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn remote_drafts_require_the_same_host_and_export_without_uploading() {
    const CHILD: &str = "ROBOTOU_REMOTE_DRAFTS_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let key = home.path().join("key");
        crate::drafts::write_test_key(&key, [31; 32]);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::remote_drafts_require_the_same_host_and_export_without_uploading")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .env("ROBOTOU_DRAFT_KEY_FILE", key)
            .env("ROBOTOU_REMOTE_DRAFTS", "1")
            .status()
            .unwrap();
        assert!(status.success(), "isolated remote recovery ended {status}");
        return;
    }
    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let local = scratch("draft-local").canonicalize().unwrap();
    std::env::set_current_dir(&local).unwrap();
    let host = new_host("drafts");
    let cache = scratch("draft-cache");
    let start = || {
        start_with_direct_remote_operand("dev-notes", false, "dev", "/home/deb/p", cache.clone()).0
    };
    let mut app = start();
    let copy = open_main(&mut app);
    app.execute("editor.insert_text", vec!["// draft\n".into()])
        .unwrap();
    wait_until(&mut app, "missing encrypted remote checkpoint", |app| {
        app.poll_drafts();
        data.join("drafts").read_dir().is_ok_and(|mut files| {
            files.any(|f| f.unwrap().path().extension().is_some_and(|e| e == "sealed"))
        })
    });
    let original = std::fs::read(&copy).unwrap();
    assert_eq!(original, b"fn main() {}\n");
    drop(app);
    std::fs::write(host.root.join("src/main.rs"), "host changed\n").unwrap();
    let mut app = start();
    app.poll_drafts();
    assert!(app.has_pending_drafts());
    host.offline.store(true, Ordering::SeqCst);
    app.review_drafts(false).unwrap();
    let review = crate::confirm::asked(&app);
    assert!(
        review.contains("deb@dev:/home/deb/p/src/main.rs"),
        "{review}"
    );
    assert!(!review.contains(cache.to_str().unwrap()));
    app.remote.workspace.as_mut().unwrap().destination = "other".into();
    app.answer_confirm(true);
    assert!(!app.has_pending_drafts());
    let ws = app.remote.workspace.as_mut().unwrap();
    ws.destination = "deb@dev".into();
    ws.root = "/different".into();
    assert!(!app.has_pending_drafts());
    app.remote.workspace.as_mut().unwrap().root = "/home/deb/p".into();
    let target = local.join("main.rs.recovered");
    app.review_drafts(false).unwrap();
    assert!(crate::confirm::asked(&app).contains(target.to_str().unwrap()));
    app.answer_confirm(true);
    assert_eq!(editor_text(&mut app, &target), "// draft\nfn main() {}\n");
    assert!(!target.exists());
    app.execute("editor.save", Vec::new()).unwrap();
    assert_eq!(
        std::fs::read_to_string(target).unwrap(),
        "// draft\nfn main() {}\n"
    );
    assert_eq!(std::fs::read(copy).unwrap(), original);
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().copies.not_on_host(),
        0
    );
    assert_eq!(host_text(&host, "src/main.rs"), "host changed\n");
}

#[test]
fn direct_remote_start_loads_and_preserves_the_current_folder_session() {
    const CHILD: &str = "ROBOTOU_DIRECT_REMOTE_LOCAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::direct_remote_start_loads_and_preserves_the_current_folder_session")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let local = scratch("direct-start-local");
    let local = std::fs::canonicalize(local).unwrap();
    std::env::set_current_dir(&local).unwrap();
    let local_name = crate::workspaces::session_for_folder(&local);
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&local_name).unwrap();
    let mut saved = App::new_with_root(&local);
    saved.persist = true;
    saved.session_name = local_name.clone();
    saved.session_lock = Some(lock);
    saved.ws.tabs[0].name = "cwd marker".into();
    saved.save_now().unwrap();
    drop(saved);
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&local_name).unwrap();
    let normalized = crate::persist::start(&local_name, false, None, Some(lock));
    normalized.save_now().unwrap();
    drop(normalized);
    let path = robotou_core::session::session_path(&local_name).unwrap();
    let before = std::fs::read(&path).unwrap();

    new_host("direct-start-local");
    let (mut app, fake) = start_with_direct_remote_operand(
        &local_name,
        false,
        "dev",
        "~/",
        scratch("direct-start-cache"),
    );
    assert_eq!(app.ws.tabs[0].name, "cwd marker");
    assert!(
        app.remote.workspace.is_some(),
        "{}; connection={:?}; pending={}",
        message(&app),
        app.remote
            .connection
            .as_ref()
            .map(|connection| connection.state()),
        app.remote.pending_open.is_some()
    );
    assert_eq!(fake.destinations.lock().unwrap().as_slice(), ["deb@dev"]);
    assert_eq!(
        app.session_name,
        crate::workspaces::session_for_host_folder("dev", "/home/deb")
    );

    app.execute("remote.close", Vec::new()).unwrap();
    assert_eq!(app.session_name, local_name);
    app.save_now().unwrap();
    drop(app);
    assert!(!before.is_empty());
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&local_name).unwrap();
    let reloaded = crate::persist::start(&local_name, false, None, Some(lock));
    assert_eq!(reloaded.ws.tabs[0].name, "cwd marker");
    assert_eq!(std::fs::canonicalize(reloaded.files_root()).unwrap(), local);
}

#[test]
fn named_direct_remote_start_and_fresh_use_the_normal_starting_session() {
    const CHILD: &str = "ROBOTOU_DIRECT_REMOTE_NAMED_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(
                "remote_tests::named_direct_remote_start_and_fresh_use_the_normal_starting_session",
            )
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    const NAME: &str = "direct-named";
    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let local = scratch("direct-named-local");
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    let mut saved = App::new_with_root(&local);
    saved.persist = true;
    saved.session_name = NAME.into();
    saved.session_lock = Some(lock);
    saved.ws.tabs[0].name = "saved named marker".into();
    saved.save_now().unwrap();
    drop(saved);

    new_host("direct-named");
    let (app, _) =
        start_with_direct_remote_operand(NAME, false, "dev", "/x", scratch("direct-named-cache"));
    assert_eq!(app.session_name, NAME);
    assert_eq!(app.ws.tabs[0].name, "saved named marker");
    assert_eq!(app.session_place, Some(("dev".into(), "/x".into())));
    app.save_now().unwrap();
    drop(app);
    let saved =
        robotou_core::session::load_session(&robotou_core::session::session_path(NAME).unwrap())
            .unwrap();
    assert_eq!(saved.reopen.unwrap().root, "/x");

    // A quit while the explicit target is still connecting cannot erase the saved one.
    let lock = crate::workspaces::SessionLock::acquire(NAME).unwrap();
    let pending = crate::persist::start_without_reopen_for_test(NAME, false, Some(lock), |_| {});
    assert!(pending.remote.connection.is_none());
    pending.save_now().unwrap();
    drop(pending);
    let saved =
        robotou_core::session::load_session(&robotou_core::session::session_path(NAME).unwrap())
            .unwrap();
    assert_eq!(saved.reopen.unwrap().target, "dev");

    new_host("direct-named-override");
    let (app, fake) = start_with_direct_remote_operand(
        NAME,
        false,
        "someone@elsewhere",
        "/override",
        scratch("direct-named-override-cache"),
    );
    assert_eq!(
        fake.destinations.lock().unwrap().as_slice(),
        ["someone@elsewhere"]
    );
    assert_eq!(
        app.session_place,
        Some(("someone@elsewhere".into(), "/override".into()))
    );
    drop(app);

    new_host("direct-named-fresh");
    let (app, _) = start_with_direct_remote_operand(
        NAME,
        true,
        "dev",
        "/fresh",
        scratch("direct-named-fresh-cache"),
    );
    assert_ne!(app.ws.tabs[0].name, "saved named marker");
    assert_eq!(app.session_name, NAME);
}

#[test]
fn busy_cwd_session_refuses_direct_remote_start_with_hint_and_no_write() {
    const CHILD: &str = "ROBOTOU_DIRECT_REMOTE_BUSY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(
                "remote_tests::busy_cwd_session_refuses_direct_remote_start_with_hint_and_no_write",
            )
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let local = std::fs::canonicalize(scratch("direct-busy-local")).unwrap();
    let name = crate::workspaces::session_for_folder(&local);
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&name).unwrap();
    let mut app = App::new_with_root(&local);
    app.persist = true;
    app.session_name = name.clone();
    app.session_lock = Some(lock);
    app.ws.tabs[0].name = "busy marker".into();
    app.save_now().unwrap();
    let path = robotou_core::session::session_path(&name).unwrap();
    let before = std::fs::read(&path).unwrap();

    let error = crate::workspaces::acquire_start(
        crate::workspaces::StartRequest::RemoteOperand,
        &name,
        None,
    )
    .err()
    .unwrap()
    .to_string();
    assert!(error.contains("open in a running robotou"), "{error}");
    assert!(
        error.contains("robotou --session NAME host:path"),
        "{error}"
    );
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn direct_remote_spellings_reopen_the_same_automatic_session_state() {
    const CHILD: &str = "ROBOTOU_DIRECT_REMOTE_IDENTITY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::direct_remote_spellings_reopen_the_same_automatic_session_state")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let local = std::fs::canonicalize(scratch("direct-identity-local")).unwrap();
    std::env::set_current_dir(&local).unwrap();
    let local_name = crate::workspaces::session_for_folder(&local);

    new_host("direct-identity-first");
    let (mut first, _) = start_with_direct_remote_operand(
        &local_name,
        false,
        "dev",
        "~/",
        scratch("direct-identity-first-cache"),
    );
    // The host names the folder; the session follows that name, not the typed spelling.
    let remote_name = crate::workspaces::session_for_host_folder("dev", "/home/deb");
    assert_eq!(first.session_name, remote_name);
    let remote_id = first.capture().session_id.unwrap();
    first.execute("remote.close", Vec::new()).unwrap();
    assert_eq!(first.session_name, local_name);
    let local_id = first.capture().session_id.unwrap();
    assert_ne!(local_id, remote_id);
    first.ws.tabs[0].name = "local marker".into();
    first.save_now().unwrap();
    drop(first);

    for (index, root) in ["~/", "/home/deb"].into_iter().enumerate() {
        new_host(&format!("direct-identity-{index}"));
        let (mut app, _) = start_with_direct_remote_operand(
            &local_name,
            false,
            "dev",
            root,
            scratch(&format!("direct-identity-{index}-cache")),
        );
        assert_eq!(app.session_name, remote_name);
        assert_eq!(app.capture().session_id.as_ref(), Some(&remote_id));
        // The window carries on with the folder session it started in (#292).
        assert_eq!(app.ws.tabs[0].name, "local marker");
        app.execute("remote.close", Vec::new()).unwrap();
        assert_eq!(app.session_name, local_name);
        assert_eq!(app.capture().session_id.as_ref(), Some(&local_id));
        assert_eq!(app.ws.tabs[0].name, "local marker");
        drop(app);
    }
    for typed in ["~/", "~", ""] {
        let spelled = crate::workspaces::session_for_host_folder("dev", typed);
        assert!(
            robotou_core::session::session_path(&spelled).is_none_or(|path| !path.exists()),
            "no session is kept under the typed spelling {typed:?}"
        );
    }
}

fn dir_files(root: PathBuf) -> DirFiles {
    DirFiles {
        root,
        fetches: Mutex::new(Vec::new()),
        hold_lists: AtomicBool::new(false),
        list_started: AtomicBool::new(false),
        list_calls: AtomicUsize::new(0),
        offline: AtomicBool::new(false),
        can_search: AtomicBool::new(true),
        store_failed: AtomicBool::new(false),
        stores: AtomicUsize::new(0),
        lose_store_reply: AtomicBool::new(false),
        hold_saves: AtomicBool::new(false),
        hold_save_replies: AtomicBool::new(false),
        store_started: AtomicBool::new(false),
        hold_moves: AtomicBool::new(false),
        hold_move_replies: AtomicBool::new(false),
        lose_move_reply: AtomicBool::new(false),
        hold_fetch_before_read: Mutex::new(None),
        hold_fetches: AtomicBool::new(false),
        fetch_started: AtomicBool::new(false),
        hold_removes: AtomicBool::new(false),
        fail_removes: AtomicBool::new(false),
        lose_removes: AtomicBool::new(false),
        remove_started: AtomicBool::new(false),
        link: Mutex::new(None),
        scoped_available: AtomicBool::new(true),
    }
}

fn fake_host_too_old() -> robotou_remote::ScopedError {
    robotou_remote::ScopedError::HostTooOld(
        "host robotou is too old for scoped file previews or folder transfers; on a host, remote server install upgrades it"
            .into(),
    )
}

fn fake_scoped_root(
    files: &DirFiles,
) -> Result<robotou_core::scoped_fs::ScopedRoot, robotou_remote::ScopedError> {
    if !files.scoped_available.load(Ordering::SeqCst) {
        return Err(fake_host_too_old());
    }
    robotou_core::scoped_fs::ScopedRoot::open(&files.root).map_err(fake_scoped_error)
}

fn fake_scoped_metadata(
    metadata: robotou_core::scoped_fs::ScopedMetadata,
) -> robotou_remote::ScopedMetadata {
    robotou_remote::ScopedMetadata {
        kind: match metadata.kind {
            robotou_core::scoped_fs::EntryKind::File => robotou_remote::ScopedEntryKind::File,
            robotou_core::scoped_fs::EntryKind::Directory => {
                robotou_remote::ScopedEntryKind::Directory
            }
            robotou_core::scoped_fs::EntryKind::Link => robotou_remote::ScopedEntryKind::Link,
            robotou_core::scoped_fs::EntryKind::Other => robotou_remote::ScopedEntryKind::Other,
        },
        size: metadata.len,
        mtime: metadata.modified,
        actual_name: None,
    }
}

fn fake_scoped_error(error: robotou_core::scoped_fs::ScopedFsError) -> robotou_remote::ScopedError {
    use robotou_core::scoped_fs::ScopedFsError;
    match error {
        ScopedFsError::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound => {
            robotou_remote::ScopedError::NotFound(source.to_string())
        }
        ScopedFsError::Io { source, .. }
            if source.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            robotou_remote::ScopedError::PermissionDenied(source.to_string())
        }
        ScopedFsError::Link { path } | ScopedFsError::Special { path } => {
            robotou_remote::ScopedError::PermissionDenied(path)
        }
        ScopedFsError::Unsupported => fake_host_too_old(),
        other => robotou_remote::ScopedError::Io(std::io::Error::other(other.to_string())),
    }
}

fn open_host_subfolder(
    _: Option<Arc<robotou_remote::HostLink>>,
    root: &str,
) -> Result<Arc<dyn robotou_remote::RemoteFiles>, String> {
    assert_eq!(root, "/home/deb/p/src");
    let parent = HOST.with(|host| host.borrow().clone()).unwrap();
    Ok(Arc::new(dir_files(parent.root.join("src"))))
}

fn open_host_or_subfolder(
    _: Option<Arc<robotou_remote::HostLink>>,
    root: &str,
) -> Result<Arc<dyn robotou_remote::RemoteFiles>, String> {
    let parent = HOST.with(|host| host.borrow().clone()).unwrap();
    match root {
        "/home/deb/p" => Ok(parent),
        "/home/deb/p/src" => Ok(Arc::new(dir_files(parent.root.join("src")))),
        _ => panic!("unexpected root {root}"),
    }
}

/// An app connected to the profile `dev` with its root open as the workspace, the local
/// project at `local`, and the cache under `cache`.
fn remote_workspace_app(local: &std::path::Path, cache: &std::path::Path) -> App {
    let (_, fake) = app_with(probe_ok());
    remote_workspace_app_with(local, cache, fake)
}

fn test_workspace(tag: &str) -> (Arc<DirFiles>, App) {
    let host = new_host(tag);
    let app = remote_workspace_app(
        &scratch(&format!("{tag}-local")),
        &scratch(&format!("{tag}-cache")),
    );
    (host, app)
}

fn recommendation_workspace(
    tag: &str,
    mixed: bool,
) -> (App, Arc<AtomicBool>, std::sync::mpsc::Receiver<String>) {
    recommendation_workspace_with_policy(tag, mixed, "always")
}

fn recommendation_workspace_with_policy(
    tag: &str,
    mixed: bool,
    policy: &str,
) -> (App, Arc<AtomicBool>, std::sync::mpsc::Receiver<String>) {
    let (host, mut app) = test_workspace(tag);
    std::fs::write(host.root.join("pyproject.toml"), "").unwrap();
    if mixed {
        std::fs::write(host.root.join("app.ts"), "").unwrap();
        std::fs::write(host.root.join("app.js"), "").unwrap();
    }
    let (tx, installs) = std::sync::mpsc::channel();
    let now_installed = Arc::new(AtomicBool::new(false));
    let installed = now_installed.clone();
    let cache = app.files_root();
    app.lsp = robotou_lsp::LspManager::new(
        robotou_lsp::LspConfig::from_toml(&format!("[lsp]\ninstall = '{policy}'")).unwrap(),
        cache.clone(),
    );
    app.lsp.set_remote_with_installer(
        cache,
        Box::new(|_, _, _, _| panic!("unexpected start")),
        Some(robotou_lsp::RemoteInstaller {
            platform: robotou_lsp::install::Platform::new("linux", "x86_64"),
            resolve: Arc::new(move |language, _, private| {
                assert!(private);
                Ok(match language {
                    "rust" | "markdown" => Some("/host/bin/tool".into()),
                    "python" if installed.load(Ordering::SeqCst) => {
                        Some("/host/bin/pyright".into())
                    }
                    "python" | "javascript" | "typescript" => None,
                    _ => panic!("unexpected lookup: {language}"),
                })
            }),
            install: Arc::new(move |language, _| {
                tx.send(language.to_string()).unwrap();
                Err("mock installation".into())
            }),
            uninstall: Arc::new(|_| panic!("unexpected removal")),
        }),
    );
    app.recommendations = Default::default();
    (app, now_installed, installs)
}

fn finish_project_check(app: &mut App) {
    let started = Instant::now();
    while !app.poll_lsp() {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn review_project_check(app: &mut App) {
    app.lsp_command(&["recommend".into()]).unwrap();
    if !matches!(app.mode, Mode::Confirm(_)) {
        finish_project_check(app);
    }
}

#[test]
fn project_downloads_remember_an_ssh_choice_without_using_the_cache_as_identity() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _, installs) =
        recommendation_workspace_with_policy("project-consent", true, "ask");
    app.set_lsp_project_directory(dir.path().to_owned());
    finish_project_check(&mut app);
    let Mode::Confirm(state) = &app.mode else {
        panic!("missing choice")
    };
    assert_eq!(state.confirm.items.len(), 2);
    assert!(installs.try_recv().is_err());
    press(&mut app, KeyCode::Char('y'));
    assert!(matches!(app.mode, Mode::Confirm(_)));
    press(&mut app, KeyCode::Esc);
    assert!(dir.path().read_dir().unwrap().next().is_none());
    app.execute("lsp.project", vec![]).unwrap();
    finish_project_check(&mut app);
    app.answer_confirm(true);
    finish_project_check(&mut app);
    let mut names = (0..2)
        .map(|_| installs.recv_timeout(Duration::from_secs(3)).unwrap())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["javascript", "python"]);
    assert!(installs.try_recv().is_err());
    assert!(app
        .lsp_status_text()
        .contains("Automatic downloads allowed"));
    let (mut next, _, installs) =
        recommendation_workspace_with_policy("project-reopened", false, "ask");
    next.set_lsp_project_directory(dir.path().to_owned());
    let old = app.remote.workspace.as_ref().unwrap();
    let new = next.remote.workspace.as_mut().unwrap();
    new.root = old.root.clone();
    new.destination = old.destination.clone();
    new.key = old.key.clone();
    finish_project_check(&mut next);
    assert!(matches!(next.mode, Mode::Normal));
    assert_eq!(
        installs.recv_timeout(Duration::from_secs(3)).unwrap(),
        "python"
    );
}

#[test]
fn project_downloads_reject_stale_choice_and_remember_no() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, _, installs) = recommendation_workspace_with_policy("project-deny", false, "ask");
    app.set_lsp_project_directory(dir.path().to_owned());
    finish_project_check(&mut app);
    app.workspace_changed();
    app.answer_confirm(true);
    assert!(dir.path().read_dir().unwrap().next().is_none());
    finish_project_check(&mut app);
    app.screen = ratatui::layout::Rect::new(0, 0, 42, 15);
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Enter);
    assert!(app
        .lsp_status_text()
        .contains("Automatic downloads disabled"));
    app.workspace_changed();
    app.poll_lsp();
    assert!(app
        .lsp_status_text()
        .contains("Automatic downloads disabled"));
    app.route_lsp(robotou_core::LspReply::InstallQuestion {
        language: "python".into(),
        server: "pyright".into(),
    });
    assert!(matches!(app.mode, Mode::Normal));
    assert!(installs.try_recv().is_err());
    app.remote
        .workspace
        .as_mut()
        .unwrap()
        .root
        .push_str("/different");
    app.workspace_changed();
    finish_project_check(&mut app);
    assert!(matches!(app.mode, Mode::Confirm(_)));
}

#[test]
fn project_downloads_cannot_install_if_saving_the_choice_fails() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let (mut app, _, installs) =
        recommendation_workspace_with_policy("project-no-write", false, "ask");
    app.set_lsp_project_directory(file.path().to_owned());
    finish_project_check(&mut app);
    app.answer_confirm(true);
    assert!(message(&app).contains("Could not save"));
    assert!(installs.try_recv().is_err());
}

#[test]
fn project_recommendations_recheck_before_showing_the_dialog() {
    let (mut app, installed, installs) = recommendation_workspace("lsp-cache", false);
    finish_project_check(&mut app);
    installed.store(true, Ordering::SeqCst);
    review_project_check(&mut app);
    assert!(matches!(app.mode, Mode::Normal));
    assert!(app
        .notices
        .history()
        .any(|n| n.text.contains("No project language servers")));
    assert!(installs.try_recv().is_err());
}

#[test]
fn project_recommendations_report_an_empty_approved_recheck() {
    let (mut app, installed, installs) = recommendation_workspace("lsp-empty", false);
    finish_project_check(&mut app);
    review_project_check(&mut app);
    installed.store(true, Ordering::SeqCst);
    app.answer_confirm(true);
    finish_project_check(&mut app);
    assert!(app
        .notices
        .history()
        .any(|n| n.text.contains("No project language servers")));
    assert!(installs.try_recv().is_err());
}

#[test]
fn project_recommendations_explicit_scan_reports_empty_background_result() {
    let (mut app, installed, _) = recommendation_workspace("lsp-pending", false);
    installed.store(true, Ordering::SeqCst);
    app.poll_lsp();
    app.lsp_command(&["scan".into()]).unwrap();
    finish_project_check(&mut app);
    assert!(
        message(&app).contains("No project language servers"),
        "{}",
        message(&app)
    );
    assert!(app
        .notices
        .history()
        .any(|n| n.text.contains("No project language servers")));
}

#[test]
fn project_recommendations_late_review_cannot_take_over_after_input() {
    let (mut app, _, installs) = recommendation_workspace("lsp-late", false);
    app.lsp_command(&["recommend".into()]).unwrap();
    app.handle_paste("");
    app.alert("new foreground status");
    finish_project_check(&mut app);
    assert_eq!(message(&app), "new foreground status");
    assert!(matches!(app.mode, Mode::Normal));
    assert!(app
        .notices
        .history()
        .any(|n| n.text.contains("lsp recommend")));
    assert!(installs.try_recv().is_err());
}

#[test]
fn project_recommendations_report_discarded_approval() {
    let (mut app, _, installs) = recommendation_workspace("lsp-discarded", false);
    finish_project_check(&mut app);
    review_project_check(&mut app);
    app.answer_confirm(true);
    app.workspace_changed();
    app.poll_lsp();
    assert!(app
        .notices
        .history()
        .any(|n| n.text.contains("Approval discarded")));
    assert!(installs.try_recv().is_err());
}

#[test]
fn project_recommendations_check_the_host_and_only_install_the_confirmed_batch() {
    let (mut app, now_installed, installs) =
        recommendation_workspace("lsp-project-recommendations", true);
    let scan = |app: &mut App| {
        app.alert("foreground transfer failed");
        finish_project_check(app);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(message(app), "foreground transfer failed");
        assert!(app
            .notices
            .history()
            .any(|notice| notice.text.contains("lsp recommend")));
        review_project_check(app);
        let Mode::Confirm(state) = &app.mode else {
            panic!("not offered")
        };
        assert_eq!(state.confirm.items.len(), 2);
        assert!(state
            .confirm
            .items
            .iter()
            .any(|s| s.starts_with("pyright ")));
        assert!(state
            .confirm
            .items
            .iter()
            .any(|s| s.starts_with("typescript-language-server ")));
        assert!(state
            .confirm
            .message
            .contains(&app.remote.workspace.as_ref().unwrap().destination));
    };
    scan(&mut app);
    app.answer_confirm(false);
    assert!(installs.try_recv().is_err());
    review_project_check(&mut app);
    app.workspace_changed();
    app.answer_confirm(true);
    assert!(message(&app).contains("lsp recommend"));
    scan(&mut app);
    assert!(installs.try_recv().is_err());
    now_installed.store(true, Ordering::SeqCst);
    app.answer_confirm(true);
    let mut seen = None;
    wait_until(&mut app, "confirmed installation", |app| {
        app.poll_lsp();
        seen = installs.try_recv().ok();
        seen.is_some()
    });
    assert_eq!(seen.as_deref(), Some("javascript"));
    assert!(installs.try_recv().is_err());
}

fn held_workspace_open(tag: &str) -> (Arc<DirFiles>, App) {
    let host = new_host(tag);
    host.hold_lists.store(true, Ordering::SeqCst);
    let mut app = App::new_with_root(&scratch(&format!("{tag}-local")));
    let (configured, transport) = app_with(probe_ok());
    app.remote.transport = transport;
    app.remote.hosts = configured.remote.hosts;
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch(&format!("{tag}-cache")));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(&mut app, "the root listing did not start", |_| {
        host.list_started.load(Ordering::SeqCst)
    });
    assert!(app.remote.opening_workspace());
    (host, app)
}

#[cfg(unix)]
fn linked_cache(tag: &str) -> PathBuf {
    let base = scratch(&format!("{tag}-base"));
    std::fs::create_dir(base.join("real")).unwrap();
    std::os::unix::fs::symlink(base.join("real"), base.join("alias")).unwrap();
    base.join("alias")
}

fn cache_with_another_resolved_name(tag: &str) -> PathBuf {
    #[cfg(unix)]
    {
        linked_cache(tag)
    }
    #[cfg(not(unix))]
    {
        scratch(&format!("{tag}-cache"))
    }
}

fn resolved_copy(app: &App, relative: &str) -> PathBuf {
    app.files_root().canonicalize().unwrap().join(relative)
}

fn host_text(host: &DirFiles, path: &str) -> String {
    std::fs::read_to_string(host.root.join(path)).unwrap()
}

/// [`remote_workspace_app`] with `ssh` run by `transport`.
fn remote_workspace_app_with(
    local: &std::path::Path,
    cache: &std::path::Path,
    transport: Arc<dyn Transport>,
) -> App {
    let mut app = App::new_with_root(local);
    let (fake_app, _) = app_with(probe_ok());
    app.remote.transport = transport;
    app.remote.hosts = fake_app.remote.hosts.clone();
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(cache.to_path_buf());
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    assert!(app.remote.workspace.is_some(), "the workspace did not open");
    app
}

fn wait_until(app: &mut App, what: &str, mut done: impl FnMut(&mut App) -> bool) {
    let start = Instant::now();
    while !done(app) {
        assert!(start.elapsed() < Duration::from_secs(10), "{what}");
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_frozen_root_listing_keeps_the_workspace_responsive_and_applies_current_text() {
    let (host, mut app, own, other) = open_before_its_workspace("held-root");
    host.list_started.store(false, Ordering::SeqCst);
    host.hold_lists.store(true, Ordering::SeqCst);
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(&mut app, "the held root listing did not start", |_| {
        host.list_started.load(Ordering::SeqCst)
    });

    assert!(
        app.remote.workspace.is_none(),
        "the old workspace stays in use"
    );
    let line = status_line(&mut app);
    assert!(line.contains("opening deb@dev:/home/deb/p…"), "{line}");
    let started = Instant::now();
    app.tick();
    assert!(started.elapsed() < Duration::from_millis(100));
    let started = Instant::now();
    press(&mut app, KeyCode::Char('x'));
    assert!(started.elapsed() < Duration::from_millis(100));
    app.execute("editor.save", Vec::new()).unwrap();
    let saved = std::fs::read(&other).unwrap();

    host.hold_lists.store(false, Ordering::SeqCst);
    settle(&mut app);
    wait_until(
        &mut app,
        "the saved file was not taken into the workspace",
        |app| is_open(app, &own),
    );
    assert_eq!(std::fs::read(&own).unwrap(), saved);
    assert_eq!(app.current_text(&own).unwrap().as_bytes(), saved);
}

#[test]
fn a_root_listing_that_answers_after_five_seconds_still_opens() {
    let (host, mut app) = held_workspace_open("five-second-opening");
    let waiting = Instant::now();
    while waiting.elapsed() < Duration::from_millis(5_100) {
        app.tick();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(app.remote.opening_workspace());

    host.hold_lists.store(false, Ordering::SeqCst);
    settle(&mut app);
    assert!(app.remote.workspace.is_some());
}

#[test]
fn reconnecting_restarts_a_frozen_root_listing_on_the_successor() {
    let host = new_host("opening-reconnect");
    host.hold_lists.store(true, Ordering::SeqCst);
    let (_server, shared) = crate::agent_remote::server_for_tests();
    shared.client().unwrap();
    let mut app = App::new_with_root(&scratch("opening-reconnect-local"));
    let (configured, transport) = app_with(probe_ok());
    app.remote.transport = transport;
    app.remote.hosts = configured.remote.hosts;
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("opening-reconnect-cache"));
    app.remote.linker = Some(Arc::new({
        let shared = Arc::clone(&shared);
        move |_, _, _| Ok(Some(Arc::clone(&shared)))
    }));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(&mut app, "the root listing did not start", |_| {
        host.list_started.load(Ordering::SeqCst)
    });
    let first_generation = app.remote.connection.as_ref().unwrap().generation();
    app.remote.connection.as_mut().unwrap().reconnect();
    settle_connection_at(&mut app, Instant::now());
    assert!(
        app.remote.connection.as_ref().unwrap().generation() > first_generation,
        "the connection was not replaced"
    );
    wait_until(&mut app, "the root was not listed on the successor", |_| {
        host.list_calls.load(Ordering::SeqCst) >= 2
    });
    assert!(app.remote.opening_workspace());

    host.hold_lists.store(false, Ordering::SeqCst);
    settle(&mut app);
    assert!(app.remote.workspace.is_some());
}

#[test]
fn only_the_newest_remote_open_can_switch_the_workspace() {
    let (host, mut app) = held_workspace_open("newest-opening");
    app.remote.open_files = open_host_or_subfolder;
    app.remote_open_at("dev", Some("/home/deb/p/src".into()));
    settle(&mut app);
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().root,
        "/home/deb/p/src"
    );

    host.hold_lists.store(false, Ordering::SeqCst);
    for _ in 0..10 {
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().root,
        "/home/deb/p/src",
        "the old root listing took effect"
    );
}

#[test]
fn recent_host_does_not_retarget_the_last_named_session() {
    use crate::persist::{start_with_setup, Reopen};
    use crate::workspaces::{self, Choice, Place, SessionLock};
    const CHILD: &str = "ROBOTOU_RECENT_HOST_SWITCH_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::recent_host_does_not_retarget_the_last_named_session")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let data = robotou_core::config::data_dir().unwrap();
    let _data = workspaces::test_data_dir(&data);
    let (_, mut first) = test_workspace("recent-host-switch");
    first.execute("session.save", vec!["alpha".into()]).unwrap();
    assert_eq!(workspaces::last_session(), "alpha");
    let place = Place::Remote {
        target: "user@beta".into(),
        root: "/srv/b".into(),
    };
    let recent = Choice::Recent {
        place,
        current: false,
        metadata: None,
    };
    let automatic = workspaces::session_for_host_folder("user@beta", "/srv/b");
    let busy = SessionLock::acquire(&automatic).unwrap();
    first.pick_workspace(recent.clone());
    assert!(!first.quit);
    assert_eq!(first.remote.workspace.as_ref().unwrap().key, "dev");
    drop(busy);
    first.pick_workspace(recent);
    let next = first.switch_to.take().unwrap();
    assert_eq!(next.session, automatic);
    drop(first);

    let (target, root) = next.recent_remote.unwrap();
    let start = |name: &str, lock, request| {
        let (configured, fake) = app_with(probe_ok());
        let mut app = start_with_setup(name, false, None, lock, request, false, |app| {
            app.remote.hosts = configured.remote.hosts;
            app.remote.transport = configured.remote.transport;
            app.remote.open_files = open_host_files_at_any_root;
            app.remote.cache_base = Some(scratch("recent-host-restore-cache"));
            app.remote.deploy.auto = crate::update::ServerUpdates::Never;
        });
        settle(&mut app);
        (app, fake)
    };
    let (mut second, fake) = start(&next.session, next.lock, Reopen::Recent { target, root });
    workspaces::set_last_session(&next.session).unwrap();
    assert_eq!(fake.destinations.lock().unwrap().as_slice(), ["user@beta"]);
    assert_eq!(second.remote.workspace.as_ref().unwrap().root, "/srv/b");
    assert_eq!(workspaces::last_session(), automatic);
    second.session_load("ALPHA").unwrap();
    let back = second.switch_to.take().unwrap();
    drop(second);
    let (restored, fake) = start(&back.session, back.lock, Reopen::Saved);
    assert_eq!(restored.session_name, "alpha");
    assert_eq!(fake.destinations.lock().unwrap().as_slice(), ["deb@dev"]);
    assert_eq!(
        restored.remote.workspace.as_ref().unwrap().root,
        "/home/deb/p"
    );
}

#[test]
fn named_sessions_follow_remote_workspace_changes() {
    let (_host, mut app) = test_workspace("session-per-host-folder");
    let root = app.remote.workspace.as_ref().unwrap().root.clone();
    assert_eq!(app.session_name, "default");
    assert!(app.session_before_host.is_none());

    // As if `--session robotou` had reopened this folder: the name follows the window.
    app.session_name = "robotou".into();
    app.remote.open_files = open_host_or_subfolder;
    app.remote_open_at("dev", Some(format!("{root}/src")));
    settle(&mut app);
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().root,
        format!("{root}/src")
    );
    assert_eq!(app.session_name, "robotou");
    assert_eq!(
        app.session_place,
        Some(("dev".to_string(), format!("{root}/src")))
    );

    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none());
    assert_eq!(app.session_name, "robotou");
    assert_eq!(app.session_place, None);
}

#[test]
fn reopening_a_sessions_own_host_folder_keeps_its_name() {
    let (_host, mut app) = test_workspace("session-own-host-folder");
    let root = app.remote.workspace.as_ref().unwrap().root.clone();
    app.session_name = "robotou".into();
    app.remote_open_at("dev", Some(root.clone()));
    settle(&mut app);
    assert_eq!(app.session_name, "robotou");
}

#[test]
fn named_session_persists_remote_parent_child_cross_host_and_close() {
    const CHILD: &str = "ROBOTOU_NAMED_REMOTE_FOLLOWS_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::named_session_persists_remote_parent_child_cross_host_and_close")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "isolated named-session regression ended {status}"
        );
        return;
    }

    const NAME: &str = "follows-window";
    let (_host, mut app) = test_workspace("named-follows-window");
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    app.persist = true;
    app.session_name = NAME.into();
    app.session_lock = Some(lock);
    app.session_before_host = None;
    app.session_before_host_lock = None;
    app.session_place = app
        .remote
        .workspace
        .as_ref()
        .map(|ws| (ws.key.clone(), ws.root.clone()));

    app.remote.open_files = open_host_or_subfolder;
    app.remote_open_at("dev", Some("/home/deb/p/src".into()));
    settle(&mut app);
    assert!(app.remote_open_at("dev", Some("/home/deb/p".into())));
    settle(&mut app);
    assert_eq!(app.session_name, NAME);
    assert_eq!(app.remote.workspace.as_ref().unwrap().root, "/home/deb/p");
    app.save_now().unwrap();
    drop(app);

    let path = robotou_core::session::session_path(NAME).unwrap();
    let parent = robotou_core::session::load_session(&path).unwrap();
    assert_eq!(parent.reopen.as_ref().unwrap().root, "/home/deb/p");

    // A startup reopen that is still waiting (or has failed) survives every intervening save.
    let mut waiting = App::from_session(
        parent.clone(),
        NAME,
        robotou_core::keymap::Keymap::defaults(),
    );
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    waiting.persist = true;
    waiting.session_lock = Some(lock);
    waiting.session_reopen = parent.reopen.clone();
    waiting.session_place = parent
        .reopen
        .as_ref()
        .map(|reopen| (reopen.target.clone(), reopen.root.clone()));
    waiting.save_now().unwrap();
    drop(waiting);
    let parent = robotou_core::session::load_session(&path).unwrap();
    assert_eq!(parent.reopen.as_ref().unwrap().root, "/home/deb/p");

    let mut app = App::from_session(
        parent.clone(),
        NAME,
        robotou_core::keymap::Keymap::defaults(),
    );
    let (configured, transport) = app_with(probe_ok());
    app.remote.transport = transport;
    app.remote.hosts = configured.remote.hosts;
    app.remote.open_files = open_host_or_subfolder;
    app.remote.cache_base = Some(scratch("named-follows-reload-cache"));
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    app.persist = true;
    app.session_lock = Some(lock);
    app.session_reopen = parent.reopen.clone();
    let reopen = parent.reopen.unwrap();
    app.session_place = Some((reopen.target.clone(), reopen.root.clone()));
    app.remote_open_at(&reopen.target, Some(reopen.root));
    settle(&mut app);
    assert_eq!(app.remote.workspace.as_ref().unwrap().root, "/home/deb/p");

    app.remote_open_at("dev", Some("/home/deb/p/src".into()));
    settle(&mut app);
    app.save_now().unwrap();
    assert_eq!(
        robotou_core::session::load_session(&path)
            .unwrap()
            .reopen
            .unwrap()
            .root,
        "/home/deb/p/src"
    );

    app.remote.open_files = open_host_files_at_any_root;
    app.remote_open_at("someone@elsewhere", Some("/home/deb/other".into()));
    settle(&mut app);
    assert_eq!(app.session_name, NAME);
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().destination,
        "someone@elsewhere"
    );
    app.save_now().unwrap();
    let cross = robotou_core::session::load_session(&path).unwrap();
    assert_eq!(cross.reopen.as_ref().unwrap().target, "someone@elsewhere");

    app.execute("remote.close", Vec::new()).unwrap();
    app.save_now().unwrap();
    assert_eq!(app.session_name, NAME);
    assert!(robotou_core::session::load_session(&path)
        .unwrap()
        .reopen
        .is_none());
}

#[test]
fn failed_startup_save_as_carries_the_reopen_and_writes_the_real_marker() {
    const CHILD: &str = "ROBOTOU_SAVE_AS_PENDING_REOPEN_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::failed_startup_save_as_carries_the_reopen_and_writes_the_real_marker")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    const OLD: &str = "pending-old";
    const NEW: &str = "pending-new";
    let data = tempfile::tempdir().unwrap();
    let _data = crate::workspaces::test_data_dir(data.path());
    let (_host, mut saved) = test_workspace("pending-save-as");
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(OLD).unwrap();
    saved.persist = true;
    saved.session_name = OLD.into();
    saved.session_lock = Some(lock);
    saved.session_place = Some(("dev".into(), "/home/deb/p".into()));
    saved.save_now().unwrap();
    drop(saved);

    let (configured, transport) = app_with(Err(SshError::Failed("offline".into())));
    let hosts = configured.remote.hosts;
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(OLD).unwrap();
    let mut app = crate::persist::start_for_test(OLD, false, Some(lock), move |app| {
        app.remote.hosts = hosts;
        app.remote.transport = transport;
        app.remote.cache_base = Some(scratch("pending-save-as-cache"));
    });
    settle(&mut app);
    assert!(app.remote.workspace.is_none());
    assert!(app.session_reopen.is_some());

    app.execute("session.save", vec![NEW.into()]).unwrap();
    assert_eq!(app.session_name, NEW);
    assert!(app.session_reopen.is_some());
    app.save_now().unwrap();
    drop(app);

    let saved =
        robotou_core::session::load_session(&robotou_core::session::session_path(NEW).unwrap())
            .unwrap();
    assert_eq!(saved.reopen.as_ref().unwrap().target, "dev");
    assert_eq!(saved.reopen.as_ref().unwrap().root, "/home/deb/p");
    assert_eq!(
        std::fs::read_to_string(data.path().join("last-session")).unwrap(),
        NEW
    );
}

#[test]
fn opening_local_from_a_named_startup_reopen_preserves_the_named_target() {
    const CHILD: &str = "ROBOTOU_PENDING_REOPEN_LOCAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::opening_local_from_a_named_startup_reopen_preserves_the_named_target")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    const NAME: &str = "pending-to-local";
    let data = tempfile::tempdir().unwrap();
    let _data = crate::workspaces::test_data_dir(data.path());
    let (host, mut saved) = test_workspace("pending-to-local");
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    saved.persist = true;
    saved.session_name = NAME.into();
    saved.session_lock = Some(lock);
    saved.session_place = Some(("dev".into(), "/home/deb/p".into()));
    saved.save_now().unwrap();
    drop(saved);

    host.list_started.store(false, Ordering::SeqCst);
    host.hold_lists.store(true, Ordering::SeqCst);
    let (configured, transport) = app_with(probe_ok());
    let hosts = configured.remote.hosts;
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    let mut app = crate::persist::start_for_test(NAME, false, Some(lock), move |app| {
        app.remote.hosts = hosts;
        app.remote.transport = transport;
        app.remote.open_files = open_host_files;
        app.remote.cache_base = Some(scratch("pending-to-local-cache"));
    });
    wait_until(&mut app, "startup listing did not begin", |_| {
        host.list_started.load(Ordering::SeqCst)
    });
    let local = app.files_root();
    app.execute("workspace.open", vec![local.to_string_lossy().into_owned()])
        .unwrap();
    let mut next = app.switch_to.take().expect("explicit local transition");
    let named =
        robotou_core::session::load_session(&robotou_core::session::session_path(NAME).unwrap())
            .unwrap();
    assert_eq!(named.reopen.as_ref().unwrap().target, "dev");
    assert_eq!(named.reopen.as_ref().unwrap().root, "/home/deb/p");
    assert_ne!(next.session, NAME);
    assert_eq!(
        next.session,
        crate::workspaces::session_for_folder(&crate::workspaces::strip_verbatim(
            local.canonicalize().unwrap()
        ))
    );

    host.hold_lists.store(false, Ordering::SeqCst);
    for _ in 0..10 {
        app.tick();
    }
    assert!(
        app.remote.workspace.is_none(),
        "a late listing moved the old app"
    );
    drop(app);

    std::env::set_current_dir(next.folder.as_ref().unwrap()).unwrap();
    let app = crate::persist::start(&next.session, next.fresh, None, next.lock.take());
    assert!(app.remote.workspace.is_none());
    assert!(app.session_reopen.is_none());
    drop(app);
}

#[test]
fn opening_the_same_local_folder_cancels_a_fresh_named_remote_open() {
    const CHILD: &str = "ROBOTOU_FRESH_PENDING_TO_LOCAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::opening_the_same_local_folder_cancels_a_fresh_named_remote_open")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    const NAME: &str = "fresh-pending-to-local";
    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let host = new_host("fresh-pending-to-local");
    host.hold_lists.store(true, Ordering::SeqCst);
    let local = scratch("fresh-pending-to-local-local");
    let mut app = App::new_with_root(&local);
    let (configured, transport) = app_with(probe_ok());
    app.remote.transport = transport;
    app.remote.hosts = configured.remote.hosts;
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("fresh-pending-to-local-cache"));
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    app.persist = true;
    app.session_name = NAME.into();
    app.session_lock = Some(lock);
    app.save_now().unwrap();

    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(&mut app, "the root listing did not start", |_| {
        host.list_started.load(Ordering::SeqCst)
    });
    app.execute("workspace.open", vec![local.to_string_lossy().into_owned()])
        .unwrap();
    let mut next = app.switch_to.take().expect("explicit local transition");
    assert_ne!(next.session, NAME);

    host.hold_lists.store(false, Ordering::SeqCst);
    for _ in 0..10 {
        app.tick();
    }
    assert!(
        app.remote.workspace.is_none(),
        "a late listing moved the window"
    );
    drop(app);

    std::env::set_current_dir(next.folder.as_ref().unwrap()).unwrap();
    let app = crate::persist::start(&next.session, next.fresh, None, next.lock.take());
    assert!(app.remote.workspace.is_none());
    assert!(app.session_reopen.is_none());
    app.save_now().unwrap();
    drop(app);

    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    let app = crate::persist::start(NAME, false, None, Some(lock));
    assert!(app.remote.workspace.is_none());
    assert!(app.session_reopen.is_none());
    assert_eq!(
        std::fs::canonicalize(app.files_root()).unwrap(),
        std::fs::canonicalize(local).unwrap()
    );
}

#[test]
fn opening_the_same_folder_cancels_a_remote_open_in_its_own_automatic_session() {
    const CHILD: &str = "ROBOTOU_AUTOMATIC_PENDING_TO_LOCAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(
                "remote_tests::opening_the_same_folder_cancels_a_remote_open_in_its_own_automatic_session",
            )
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let host = new_host("automatic-pending-to-local");
    host.hold_lists.store(true, Ordering::SeqCst);
    let local = scratch("automatic-pending-to-local-local");
    let real = std::fs::canonicalize(&local).unwrap();
    let mut app = App::new_with_root(&local);
    let (configured, transport) = app_with(probe_ok());
    app.remote.transport = transport;
    app.remote.hosts = configured.remote.hosts;
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("automatic-pending-to-local-cache"));
    let requested =
        crate::workspaces::session_for_folder(&crate::workspaces::strip_verbatim(real.clone()));
    let (name, lock) = crate::workspaces::SessionLock::acquire_resolved(&requested).unwrap();
    app.persist = true;
    app.session_name = name.clone();
    app.session_lock = Some(lock);
    app.save_now().unwrap();

    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(&mut app, "the root listing did not start", |_| {
        host.list_started.load(Ordering::SeqCst)
    });
    app.execute("workspace.open", vec![local.to_string_lossy().into_owned()])
        .unwrap();
    assert!(
        app.switch_to.is_none(),
        "the window stays in its own session"
    );
    assert!(
        !app.remote.opening_outstanding(),
        "the remote open was called off"
    );

    host.hold_lists.store(false, Ordering::SeqCst);
    for _ in 0..10 {
        app.tick();
    }
    assert!(
        app.remote.workspace.is_none(),
        "a late listing moved the window"
    );
    assert_eq!(app.session_name, name);
    assert!(
        crate::workspaces::SessionLock::acquire_resolved(&name).is_err(),
        "the window still owns its session"
    );
    app.save_now().unwrap();
    drop(app);

    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&name).unwrap();
    std::env::set_current_dir(&real).unwrap();
    let app = crate::persist::start(&name, false, None, Some(lock));
    assert!(app.remote.workspace.is_none());
    assert!(app.session_reopen.is_none());
}

#[test]
fn closing_a_failed_automatic_startup_returns_to_the_local_folder_session() {
    const CHILD: &str = "ROBOTOU_AUTO_PENDING_CLOSE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::closing_a_failed_automatic_startup_returns_to_the_local_folder_session")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = tempfile::tempdir().unwrap();
    let _data = crate::workspaces::test_data_dir(data.path());
    let (_host, mut saved) = test_workspace("automatic-pending-close");
    let remote_name = crate::workspaces::session_for_host_folder("dev", "/home/deb/p");
    let local_root = saved.local_root();
    let local_name = crate::workspaces::session_for_folder(&local_root);
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&remote_name).unwrap();
    saved.persist = true;
    saved.session_name = remote_name.clone();
    saved.session_lock = Some(lock);
    saved.session_place = Some(("dev".into(), "/home/deb/p".into()));
    saved.save_now().unwrap();
    drop(saved);

    let (configured, transport) = app_with(Err(SshError::Failed("offline".into())));
    let hosts = configured.remote.hosts;
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&remote_name).unwrap();
    let mut app = crate::persist::start_for_test(&remote_name, false, Some(lock), move |app| {
        app.remote.hosts = hosts;
        app.remote.transport = transport;
        app.remote.cache_base = Some(scratch("automatic-pending-close-cache"));
    });
    settle(&mut app);
    app.execute("remote.close", Vec::new()).unwrap();
    assert_eq!(app.session_name, local_name);
    assert!(app.session_reopen.is_none());
    app.save_now().unwrap();

    let remote = robotou_core::session::load_session(
        &robotou_core::session::session_path(&remote_name).unwrap(),
    )
    .unwrap();
    assert_eq!(remote.reopen.unwrap().target, "dev");
    let local = robotou_core::session::load_session(
        &robotou_core::session::session_path(&local_name).unwrap(),
    )
    .unwrap();
    assert!(local.reopen.is_none());
    assert_eq!(
        std::fs::read_to_string(data.path().join("last-session")).unwrap(),
        local_name
    );
}

#[cfg(unix)]
#[test]
fn closing_a_failed_automatic_startup_keeps_the_symlink_local_root_name() {
    const CHILD: &str = "ROBOTOU_AUTO_PENDING_SYMLINK_CLOSE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(
                "remote_tests::closing_a_failed_automatic_startup_keeps_the_symlink_local_root_name",
            )
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = tempfile::tempdir().unwrap();
    let _data = crate::workspaces::test_data_dir(data.path());
    let real = scratch("automatic-pending-symlink-close-real");
    let link = real.with_file_name("automatic-pending-symlink-close-link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    new_host("automatic-pending-symlink-close");
    let mut saved = remote_workspace_app(
        &link,
        &scratch("automatic-pending-symlink-close-cache-saved"),
    );
    let remote_name = crate::workspaces::session_for_host_folder("dev", "/home/deb/p");
    let local_name = crate::workspaces::session_for_folder(&link);
    let canonical_name = crate::workspaces::session_for_folder(&real);
    assert_ne!(local_name, canonical_name);
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&remote_name).unwrap();
    saved.persist = true;
    saved.session_name = remote_name.clone();
    saved.session_lock = Some(lock);
    saved.session_place = Some(("dev".into(), "/home/deb/p".into()));
    saved.save_now().unwrap();
    drop(saved);

    let (configured, transport) = app_with(Err(SshError::Failed("offline".into())));
    let hosts = configured.remote.hosts;
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&remote_name).unwrap();
    let mut app = crate::persist::start_for_test(&remote_name, false, Some(lock), move |app| {
        app.remote.hosts = hosts;
        app.remote.transport = transport;
        app.remote.cache_base = Some(scratch("automatic-pending-symlink-close-cache"));
    });
    settle(&mut app);
    app.execute("remote.close", Vec::new()).unwrap();
    assert_eq!(app.session_name, local_name);
    assert!(
        robotou_core::session::session_path(&canonical_name)
            .unwrap()
            .try_exists()
            .is_ok_and(|exists| !exists),
        "returning from SSH must not create the canonical spelling"
    );
}

#[test]
fn failed_automatic_close_preparation_keeps_the_opening_running() {
    const CHILD: &str = "ROBOTOU_AUTO_CLOSE_PREP_FAILURE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::failed_automatic_close_preparation_keeps_the_opening_running")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let (host, mut saved) = test_workspace("automatic-close-preparation");
    let remote_name = crate::workspaces::session_for_host_folder("dev", "/home/deb/p");
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&remote_name).unwrap();
    saved.persist = true;
    saved.session_name = remote_name.clone();
    saved.session_lock = Some(lock);
    saved.session_place = Some(("dev".into(), "/home/deb/p".into()));
    saved.save_now().unwrap();
    drop(saved);

    let marker = data.join("last-session");
    std::fs::create_dir(&marker).unwrap();
    // The saved workspace may still have background reads of this folder.
    // Only the restored workspace may signal that its listing has started.
    let host = Arc::new(dir_files(host.root.clone()));
    HOST.with(|slot| *slot.borrow_mut() = Some(host.clone()));
    host.hold_lists.store(true, Ordering::SeqCst);
    let (configured, transport) = app_with(probe_ok());
    let hosts = configured.remote.hosts;
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&remote_name).unwrap();
    let mut app = crate::persist::start_for_test(&remote_name, false, Some(lock), move |app| {
        app.remote.hosts = hosts;
        app.remote.transport = transport;
        app.remote.open_files = open_host_files;
        app.remote.cache_base = Some(scratch("automatic-close-preparation-cache"));
    });
    wait_until(&mut app, "startup listing did not begin", |_| {
        host.list_started.load(Ordering::SeqCst)
    });

    assert!(
        app.remote.opening_workspace(),
        "startup listing must be held"
    );
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(message(&app).contains("cannot update last-session"));
    assert!(app.remote.opening_workspace());
    assert_eq!(app.session_name, remote_name);
    assert!(app.session_lock.is_some());
    assert!(app.session_reopen.is_some());

    std::fs::remove_dir(&marker).unwrap();
    host.hold_lists.store(false, Ordering::SeqCst);
    settle(&mut app);
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().destination,
        "deb@dev"
    );
}

#[test]
fn host_folder_sessions_are_valid_and_apart() {
    let a = crate::workspaces::session_for_host_folder("dev", "/home/deb/p");
    let b = crate::workspaces::session_for_host_folder("other", "/home/deb/p");
    let c = crate::workspaces::session_for_host_folder("dev", "C:\\Users\\deb\\p");
    assert!(a.starts_with("folder-dev-p-"), "{a}");
    assert_ne!(a, b);
    for name in [&a, &b, &c] {
        assert!(
            robotou_core::session::session_path(name).is_some(),
            "{name}"
        );
    }
}

#[test]
fn failed_cross_host_preparation_keeps_the_named_workspace_connection_and_marker() {
    const CHILD: &str = "ROBOTOU_CROSS_HOST_ATOMIC_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::failed_cross_host_preparation_keeps_the_named_workspace_connection_and_marker")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    const NAME: &str = "atomic-cross-host";
    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    crate::workspaces::set_last_session("before-marker-failure").unwrap();
    let marker = data.join("last-session");
    std::fs::remove_file(&marker).unwrap();
    std::fs::create_dir(&marker).unwrap();

    let (_host, mut app) = test_workspace("atomic-cross-host");
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    app.persist = true;
    app.session_name = NAME.into();
    app.session_lock = Some(lock);
    app.session_place = Some(("dev".into(), "/home/deb/p".into()));
    app.save_now().unwrap();

    let original_root = app.remote.workspace.as_ref().unwrap().root.clone();
    app.remote.open_files = open_host_files_at_any_root;
    assert!(!app.remote_open_at("someone@elsewhere", Some("/home/deb/other".into())));

    assert!(message(&app).contains("cannot update last-session"));
    assert!(marker.is_dir());
    assert!(app.remote.pending_open.is_none());
    let workspace = app.remote.workspace.as_ref().unwrap();
    assert_eq!(workspace.destination, "deb@dev");
    assert_eq!(workspace.root, original_root);
    assert_eq!(app.session_name, NAME);
    assert!(app.session_lock.is_some());
    assert!(crate::workspaces::SessionLock::acquire("ATOMIC-CROSS-HOST").is_err());
    assert_eq!(
        app.remote.connection.as_ref().unwrap().destination(),
        "deb@dev"
    );
    let saved =
        robotou_core::session::load_session(&robotou_core::session::session_path(NAME).unwrap())
            .unwrap();
    assert_eq!(saved.reopen.unwrap().target, "dev");
}

#[test]
fn failed_cross_host_connection_keeps_the_named_reopen() {
    const CHILD: &str = "ROBOTOU_CROSS_HOST_CONNECT_FAILURE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::failed_cross_host_connection_keeps_the_named_reopen")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    const NAME: &str = "cross-host-connect-failure";
    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let (_, mut app) = test_workspace("cross-host-connect-failure");
    let original_root = app.remote.workspace.as_ref().unwrap().root.clone();
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(NAME).unwrap();
    app.persist = true;
    app.session_name = NAME.into();
    app.session_lock = Some(lock);
    app.session_place = Some(("dev".into(), original_root.clone()));
    app.save_now().unwrap();
    app.remote.transport = Arc::new(FakeSsh {
        answer: Err(SshError::Failed("refused".into())),
        destinations: Mutex::new(Vec::new()),
    });

    assert!(app.remote_open_at("someone@elsewhere", Some("/".into())));
    settle(&mut app);

    assert!(app.remote.workspace.is_none());
    assert_eq!(app.session_name, NAME);
    assert!(app.session_lock.is_some());
    assert!(crate::workspaces::SessionLock::acquire("CROSS-HOST-CONNECT-FAILURE").is_err());
    assert_eq!(
        app.remote.connection.as_ref().unwrap().destination(),
        "someone@elsewhere"
    );
    let reopen = app.session_reopen.as_ref().unwrap();
    assert_eq!(reopen.target, "dev");
    assert_eq!(reopen.root, original_root);
    let saved =
        robotou_core::session::load_session(&robotou_core::session::session_path(NAME).unwrap())
            .unwrap();
    assert_eq!(saved.reopen.as_ref(), app.session_reopen.as_ref());
}

#[test]
fn refusing_a_cross_host_open_keeps_the_current_connection() {
    let (_, mut app) = test_workspace("cross-host-refusal");
    let copy = open_main(&mut app);
    let before = editor_text(&mut app, &copy);
    app.remote.open_files = open_host_files_at_any_root;

    app.remote_open_at("someone@elsewhere", Some("/home/deb/other".into()));
    settle(&mut app);

    assert_eq!(
        app.remote.workspace.as_ref().unwrap().destination,
        "deb@dev"
    );
    assert!(
        message(&app).contains("close src/main.rs"),
        "{}",
        message(&app)
    );
    assert_eq!(editor_text(&mut app, &copy), before);
    assert_eq!(
        app.remote.connection.as_ref().unwrap().destination(),
        "deb@dev",
        "a refused opening discarded the current workspace's connection"
    );
}

#[test]
fn a_refused_first_quit_leaves_a_remote_open_running() {
    let (host, mut app) = held_workspace_open("quit-keeps-opening");
    let local = app.files_root().join("notes.txt");
    std::fs::write(&local, "saved\n").unwrap();
    app.open_file(local.clone());
    editor_text(&mut app, &local);
    app.execute("editor.insert_text", vec!["unsaved\n".into()])
        .unwrap();

    app.execute("app.quit", Vec::new()).unwrap();

    assert!(!app.quit);
    assert!(app.remote.opening_workspace());
    host.hold_lists.store(false, Ordering::SeqCst);
    settle(&mut app);
    assert!(app.remote.workspace.is_some());
}

#[test]
fn workspace_and_connection_changes_cancel_a_held_remote_open() {
    for action in [
        "ssh connect",
        "ssh disconnect",
        "remote close",
        "workspace open",
        "detach",
        "quit",
    ] {
        let (host, mut app) = held_workspace_open(&action.replace(' ', "-"));
        match action {
            "ssh connect" => app
                .execute("ssh.connect", vec!["someone@elsewhere".into()])
                .unwrap(),
            "ssh disconnect" => app.execute("ssh.disconnect", Vec::new()).unwrap(),
            "remote close" => app.execute("remote.close", Vec::new()).unwrap(),
            "workspace open" => {
                let other = scratch("cancel-opening-workspace");
                app.execute("workspace.open", vec![other.to_string_lossy().into_owned()])
                    .unwrap();
            }
            "detach" => app.execute("app.detach", Vec::new()).unwrap(),
            "quit" => confirm_quit(&mut app),
            _ => unreachable!(),
        }
        assert!(
            !app.remote.opening_workspace(),
            "{action} did not cancel it"
        );
        host.hold_lists.store(false, Ordering::SeqCst);
        for _ in 0..10 {
            app.poll_remote();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            app.remote.workspace.is_none(),
            "a late answer survived {action}"
        );
    }
}

/// An empty folder of this call's own: tests run side by side, and two may use the same name.
fn scratch(name: &str) -> PathBuf {
    crate::test_temp::dir(name)
}

/// The text the editor shows for `path`, once it is open.
fn editor_text(app: &mut App, path: &std::path::Path) -> String {
    let start = Instant::now();
    while !app.panes.values().any(|p| p.open_file_text(path).is_some()) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the file never opened; status: {}; workspace: {:?}",
            status_line(app),
            app.remote
                .workspace
                .as_ref()
                .map(|ws| (ws.copies.entries.clone(), ws.file_ops.busy()))
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    app.panes
        .values()
        .find_map(|p| p.open_file_text(path))
        .unwrap()
}

fn open_copy(app: &mut App, path: &std::path::Path) {
    app.open_file(path.to_path_buf());
    editor_text(app, path);
}

fn open_main(app: &mut App) -> PathBuf {
    let copy = app.files_root().join("src/main.rs");
    open_copy(app, &copy);
    copy
}

fn insert_and_save(app: &mut App, text: &str) {
    app.execute("editor.insert_text", vec![text.into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
}

/// Opens `src/main.rs` of the workspace, types `text` at its start and saves.
fn edit_and_save(app: &mut App, text: &str) -> PathBuf {
    let copy = app.files_root().join("src").join("main.rs");
    app.open_file(copy.clone());
    editor_text(app, &copy);
    insert_and_save(app, text);
    copy
}

fn files_idle(app: &App) -> bool {
    app.remote
        .workspace
        .as_ref()
        .is_none_or(|ws| !ws.file_ops.has_running())
}

fn move_idle(app: &App) -> bool {
    app.remote
        .workspace
        .as_ref()
        .is_none_or(|ws| !ws.file_ops.move_in_progress())
}

fn moved_save_done(app: &App, host: &DirFiles) -> bool {
    files_idle(app) && host_text(host, "code/main.rs").starts_with("// saved while moving")
}

/// Ticks until no file is being fetched or saved.
fn settle_files(app: &mut App) {
    wait_until(app, "files kept being fetched or saved", |app| {
        app.remote
            .workspace
            .as_ref()
            .is_none_or(|ws| ws.file_ops.busy() == (0, 0))
    });
}

fn state_of(app: &App, rel: &str) -> Option<crate::remote_files::CopyState> {
    let ws = app.remote.workspace.as_ref()?;
    ws.copies.entries.get(rel).map(|e| e.state.clone())
}

#[test]
fn queued_save_failure_and_remote_push_use_a_fresh_upload_identity() {
    let (host, mut app) = test_workspace("queued-save-push-identity");
    let copy = open_main(&mut app);
    host.hold_saves.store(true, Ordering::SeqCst);
    host.hold_save_replies.store(true, Ordering::SeqCst);

    insert_and_save(&mut app, "// save two\n");
    wait_until(&mut app, "the first save did not start", |_| {
        host.store_started.load(Ordering::SeqCst)
    });
    insert_and_save(&mut app, "// save three\n");
    assert_eq!(
        app.remote
            .workspace
            .as_ref()
            .unwrap()
            .file_ops
            .pending_generation(&copy),
        Some(2)
    );

    host.hold_saves.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the first save did not reach the host", |_| {
        host_text(&host, "src/main.rs").starts_with("// save two")
    });
    host.offline.store(true, Ordering::SeqCst);
    host.hold_save_replies.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    assert!(matches!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::Unsent { .. })
    ));
    assert_eq!(
        app.remote
            .workspace
            .as_ref()
            .unwrap()
            .file_ops
            .pending_generation(&copy),
        None
    );

    host.offline.store(false, Ordering::SeqCst);
    host.store_started.store(false, Ordering::SeqCst);
    host.hold_saves.store(true, Ordering::SeqCst);
    app.execute("remote.push", Vec::new()).unwrap();
    wait_until(&mut app, "remote push did not start", |_| {
        host.store_started.load(Ordering::SeqCst)
    });
    assert_eq!(
        app.remote
            .workspace
            .as_ref()
            .unwrap()
            .file_ops
            .pending_generation(&copy),
        Some(3)
    );
    host.hold_saves.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    assert_eq!(
        host_text(&host, "src/main.rs"),
        std::fs::read_to_string(copy).unwrap()
    );
}

#[test]
fn a_save_failure_that_reports_after_reconnect_is_retried() {
    let host = new_host("late-save-reconnect");
    let (_old_run, shared) = crate::agent_remote::server_for_tests();
    let (old_client, _) = shared.client().unwrap();
    let (_fresh_run, fresh) = crate::agent_remote::server_for_tests();
    let (fresh_client, _) = fresh.client().unwrap();
    let (settings, fake) = app_with(probe_ok());
    let mut app = App::new_with_root(&scratch("late-save-reconnect-local"));
    app.remote.transport = fake;
    app.remote.hosts = settings.remote.hosts.clone();
    app.remote.open_files = open_host_files_on_connection;
    app.remote.cache_base = Some(scratch("late-save-reconnect-cache"));
    app.remote.linker = Some(Arc::new({
        let shared = Arc::clone(&shared);
        move |_, _, _| Ok(Some(Arc::clone(&shared)))
    }));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);

    let copy = app.files_root().join("src/main.rs");
    app.open_file(copy.clone());
    editor_text(&mut app, &copy);
    host.hold_saves.store(true, Ordering::SeqCst);
    app.execute("editor.insert_text", vec!["// late save\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    assert_eq!(app.remote.workspace.as_ref().unwrap().file_ops.busy().1, 1);

    old_client.stop().unwrap();
    let start = Instant::now();
    while !old_client.is_closed() {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    app.remote.linker = Some(Arc::new(move |_, _, _| Ok(Some(Arc::clone(&fresh)))));
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    let start = Instant::now();
    loop {
        let conn = app.remote.connection.as_mut().unwrap();
        conn.poll();
        if matches!(conn.state(), ConnectionState::Connected(_)) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    app.poll_remote();
    assert_eq!(shared.generation(), 2);
    assert_eq!(app.remote.workspace.as_ref().unwrap().file_ops.busy().1, 1);

    host.offline.store(true, Ordering::SeqCst);
    host.hold_saves.store(false, Ordering::SeqCst);
    let start = Instant::now();
    while !host.store_failed.load(Ordering::SeqCst) {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(2));
    }
    host.offline.store(false, Ordering::SeqCst);
    settle_files(&mut app);

    assert_eq!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::OnHost)
    );
    assert_eq!(
        std::fs::read(host.root.join("src/main.rs")).unwrap(),
        std::fs::read(&copy).unwrap()
    );
    fresh_client.stop().unwrap();
}

#[test]
fn reconnect_leaves_unsent_and_unsaved_text_and_queued_saves_alone() {
    let host = new_host("kept-text-reconnect");
    let mut app = remote_workspace_app(
        &scratch("kept-text-reconnect-local"),
        &scratch("kept-text-reconnect-cache"),
    );
    *host.link.lock().unwrap() = app.remote.connection.as_ref().unwrap().link();
    let shared = app.remote.workspace.as_ref().unwrap().host_link().unwrap();
    let cached = app.files_root().join("src/main.rs");
    app.open_file(cached.clone());
    editor_text(&mut app, &cached);
    host.offline.store(true, Ordering::SeqCst);
    let copy = edit_and_save(&mut app, "// unsent\n");
    settle_files(&mut app);
    assert!(matches!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::Unsent { .. })
    ));
    app.execute("editor.insert_text", vec!["// unsaved\n".into()])
        .unwrap();
    let dirty_text = editor_text(&mut app, &copy);
    let saved_text = std::fs::read(&copy).unwrap();
    let entries = app
        .remote
        .workspace
        .as_ref()
        .unwrap()
        .copies
        .entries
        .clone();
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    assert!(Arc::ptr_eq(
        &shared,
        &app.remote.workspace.as_ref().unwrap().host_link().unwrap()
    ));
    assert_eq!(editor_text(&mut app, &copy), dirty_text);
    assert_eq!(std::fs::read(&copy).unwrap(), saved_text);
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().copies.entries,
        entries
    );
    host.offline.store(false, Ordering::SeqCst);
    host.hold_saves.store(true, Ordering::SeqCst);
    app.execute("editor.save", Vec::new()).unwrap();
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    assert_eq!(app.remote.workspace.as_ref().unwrap().file_ops.busy().1, 1);
    host.hold_saves.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        dirty_text
    );
    assert_eq!(editor_text(&mut app, &copy), dirty_text);
}

#[cfg(unix)]
#[test]
fn a_terminal_waits_without_an_extra_login_and_reattaches_after_automatic_handoff() {
    use robotou_core::Pane;
    use robotou_remote::server_files::Link;
    use std::sync::atomic::AtomicUsize;
    new_host("terminal-handoff");
    let (old_run, old) = crate::agent_remote::server_for_tests();
    let (old_client, _) = old.client().unwrap();
    let (_fresh_run, fresh) = crate::agent_remote::server_for_tests();
    let (fresh_client, _) = fresh.client().unwrap();
    let opens = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&opens);
    let shared = Arc::new(robotou_remote::HostLink::new({
        let old_client = old_client.clone();
        move || {
            if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(Link::client(old_client.clone()))
            } else {
                Err(std::io::Error::other("a terminal tried another login"))
            }
        }
    }));
    let links = Mutex::new(std::collections::VecDeque::from([
        Arc::clone(&shared),
        Arc::clone(&fresh),
    ]));
    let (settings, _) = app_with(probe_ok());
    let ssh = Arc::new(SwitchSsh {
        down: AtomicBool::new(false),
        runs: AtomicUsize::new(0),
    });
    let local = scratch("terminal-handoff-local");
    let mut app = App::new_with_root(&local);
    app.remote.transport = ssh.clone();
    app.remote.hosts = settings.remote.hosts.clone();
    app.remote.open_files = open_host_files_on_connection;
    app.remote.cache_base = Some(scratch("terminal-handoff-cache"));
    app.remote.linker = Some(Arc::new(move |_, _, _| {
        Ok(Some(
            links
                .lock()
                .unwrap()
                .pop_front()
                .expect("one server link per connection"),
        ))
    }));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    let name = "handoff-terminal";
    let mut pane = robotou_term::TerminalPane::new(local);
    let dial = Arc::clone(&shared);
    pane.set_host_dialer(Arc::new(move || {
        dial.try_client().map(|(client, _)| client)
    }));
    pane.open_command(
        name,
        robotou_term::session::HOST_PROGRAM,
        &[name.into(), old_run.path().to_string_lossy().into_owned()],
        true,
        Duration::from_millis(100),
    )
    .unwrap();
    let since = Instant::now();
    while !robotou_core::Pane::host_terminal_shown(&pane, name) {
        pane.tick();
        assert!(since.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    ssh.down.store(true, Ordering::SeqCst);
    old_client.stop().unwrap();
    while !old_client.is_closed() {
        assert!(since.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    loop {
        pane.tick();
        if pane
            .recent_output_in(name, 20)
            .unwrap()
            .contains("reconnecting")
        {
            break;
        }
        assert!(since.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    app.panes.insert(app.docks.terminal, Box::new(pane));
    let worker = {
        let shared = Arc::clone(&shared);
        std::thread::spawn(move || shared.client().is_ok())
    };
    assert!(!worker.join().unwrap());
    assert_eq!(opens.load(Ordering::SeqCst), 1);

    wait_until(&mut app, "the lost connection was not noticed", |app| {
        matches!(
            app.remote
                .connection
                .as_ref()
                .map(|connection| connection.state()),
            Some(ConnectionState::Unreachable(_))
        )
    });
    let mut now = Instant::now();
    for _ in 0..robotou_core::RECONNECT_TRIES {
        now += Duration::from_secs(600);
        app.remote.connection.as_mut().unwrap().poll_at(now);
        settle_connection_at(&mut app, now);
    }
    assert!(app.remote.connection.as_ref().unwrap().retrying_slowly());
    ssh.down.store(false, Ordering::SeqCst);
    now += Duration::from_secs(600);
    app.remote.connection.as_mut().unwrap().poll_at(now);
    settle_connection_at(&mut app, now);
    app.poll_remote();

    wait_until(
        &mut app,
        "the connection did not come back by itself",
        |app| {
            app.remote.connection.as_ref().is_some_and(|connection| {
                matches!(connection.state(), ConnectionState::Connected(_))
                    && connection.generation() == 2
            })
        },
    );
    std::thread::sleep(Duration::from_millis(150));
    let tick_started = Instant::now();
    app.tick();
    let elapsed = tick_started.elapsed();
    assert!(Arc::ptr_eq(
        &shared,
        &app.remote.connection.as_ref().unwrap().link().unwrap()
    ));
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    fresh_client.stop().unwrap();
    assert!(
        elapsed < Duration::from_millis(500),
        "the UI tick waited {elapsed:?} while handing off the ready connection"
    );
}

#[test]
fn the_connection_handoff_restarts_failed_language_servers_without_a_background_login() {
    use robotou_lsp::testing::{fake_spawner, FakeOpts};
    use robotou_lsp::{LspConfig, LspManager, ServerState};
    use std::sync::atomic::AtomicUsize;
    new_host("background-lsp");
    let (_old_run, old) = crate::agent_remote::server_for_tests();
    let (old_client, _) = old.client().unwrap();
    let (_background_run, background) = crate::agent_remote::server_for_tests();
    let (background_client, _) = background.client().unwrap();
    let opens = Arc::new(AtomicUsize::new(0));
    let shared = Arc::new(robotou_remote::HostLink::new({
        let old_client = old_client.clone();
        let background_client = background_client.clone();
        let opens = Arc::clone(&opens);
        move || {
            Ok(robotou_remote::server_files::Link::client(
                if opens.fetch_add(1, Ordering::SeqCst) == 0 {
                    old_client.clone()
                } else {
                    background_client.clone()
                },
            ))
        }
    }));
    let (settings, fake) = app_with(probe_ok());
    let local = scratch("background-lsp-local");
    let mut app = App::new_with_root(&local);
    app.remote.transport = fake;
    app.remote.hosts = settings.remote.hosts.clone();
    app.remote.open_files = open_host_files_on_connection;
    app.remote.cache_base = Some(scratch("background-lsp-cache"));
    app.remote.linker = Some(Arc::new({
        let shared = Arc::clone(&shared);
        move |_, _, _| Ok(Some(Arc::clone(&shared)))
    }));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    let cache = app.files_root();
    let (log, _messages) = std::sync::mpsc::channel();
    let spawns = Arc::new(AtomicUsize::new(0));
    let mut spawner = fake_spawner(FakeOpts::default(), log, Arc::clone(&spawns));
    let route = Arc::new(Mutex::new(None));
    app.lsp = LspManager::with_spawner(
        LspConfig::defaults(),
        local,
        Box::new(|_, _, _, _| panic!("no local language server")),
    );
    app.lsp.set_remote(
        cache.clone(),
        Box::new({
            let route = Arc::clone(&route);
            move |id, argv, cwd, events| {
                *route.lock().unwrap() = Some((id, events.clone()));
                spawner(id, argv, cwd, events)
            }
        }),
    );
    app.open_file(cache.join("src/main.rs"));
    wait_until(&mut app, "the language server did not start", |app| {
        app.lsp
            .status()
            .iter()
            .any(|s| s.state == ServerState::Running)
    });
    old_client.stop().unwrap();
    let since = Instant::now();
    while !old_client.is_closed() {
        assert!(since.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    let (id, events) = route.lock().unwrap().clone().unwrap();
    events
        .send((
            id,
            robotou_lsp::client::Incoming::Closed {
                reason: "the connection ended".into(),
            },
        ))
        .unwrap();
    app.poll_lsp();
    assert!(matches!(app.lsp.status()[0].state, ServerState::Failed(_)));
    // Files, git, forwards and terminals wait for the connection owner instead of logging in.
    assert!(shared.client().is_err());
    assert_eq!(shared.generation(), 1);
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    let (_fresh_run, fresh) = crate::agent_remote::server_for_tests();
    let (fresh_client, _) = fresh.client().unwrap();
    app.remote.linker = Some(Arc::new(move |_, _, _| Ok(Some(Arc::clone(&fresh)))));
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    assert!(Arc::ptr_eq(
        &shared,
        &app.remote.connection.as_ref().unwrap().link().unwrap()
    ));
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    assert!(
        !background_client.is_closed(),
        "the unused background client must not be consumed"
    );
    wait_until(
        &mut app,
        "the language server did not restart after the handoff",
        |app| {
            spawns.load(Ordering::SeqCst) == 2
                && app
                    .lsp
                    .status()
                    .iter()
                    .any(|s| s.state == ServerState::Running)
        },
    );
    app.lsp.restart_remote();
    wait_until(&mut app, "explicit restart did not work", |app| {
        app.lsp
            .status()
            .iter()
            .any(|s| s.state == ServerState::Running)
    });
    assert_eq!(spawns.load(Ordering::SeqCst), 3);
    app.lsp.shutdown_all();
    background_client.stop().unwrap();
    fresh_client.stop().unwrap();
}

#[test]
fn reconnecting_a_workspaces_server_reuses_its_shared_link() {
    new_host("reconnect-link");
    let (settings, fake) = app_with(probe_ok());
    let mut app = App::new_with_root(&scratch("local-reconnect-link"));
    app.remote.transport = fake;
    app.remote.hosts = settings.remote.hosts.clone();
    app.remote.open_files = open_host_files_on_connection;
    app.remote.cache_base = Some(scratch("cache-reconnect-link"));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);

    let shared = app.remote.workspace.as_ref().unwrap().host_link().unwrap();
    let connected = app.remote.connection.as_ref().unwrap().link().unwrap();
    assert!(Arc::ptr_eq(&shared, &connected));
    let listener = std::net::TcpListener::bind((robotou_remote::forward::LOOPBACK, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let rule = robotou_remote::forward::ForwardRule {
        local: port,
        host: "localhost".into(),
        remote: port,
    };
    app.remote
        .forwards
        .push(robotou_remote::forward::Forward::on(listener, Arc::clone(&shared), rule).unwrap());

    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    let reconnected = app.remote.connection.as_ref().unwrap().link().unwrap();
    assert!(Arc::ptr_eq(&shared, &reconnected));
    assert_eq!(app.remote.forwards.len(), 1);
    assert!(Arc::ptr_eq(
        &shared,
        &app.remote.workspace.as_ref().unwrap().host_link().unwrap()
    ));

    let other_report = REPORT.replace(
        "server=/home/deb/.robotou/bin/robotou",
        "server=/opt/robotou",
    );
    app.remote.transport = Arc::new(FakeSsh {
        answer: Ok(RunOutput {
            status: Some(0),
            stdout: other_report.into_bytes(),
            stderr: String::new(),
        }),
        destinations: Mutex::new(Vec::new()),
    });
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    let other_server = app.remote.connection.as_ref().unwrap().link().unwrap();
    assert!(!Arc::ptr_eq(&shared, &other_server));
    assert!(Arc::ptr_eq(
        &shared,
        &app.remote.workspace.as_ref().unwrap().host_link().unwrap()
    ));
}

#[test]
fn reconnecting_an_ended_workspace_link_restarts_its_language_server() {
    use robotou_lsp::testing::{fake_spawner, FakeOpts};
    use robotou_lsp::{LspConfig, LspManager, ServerState};
    use std::sync::atomic::AtomicUsize;

    new_host("lsp-reconnect");
    let (_old_run, shared) = crate::agent_remote::server_for_tests();
    let (old_client, _) = shared.client().unwrap();
    let (_fresh_run, fresh) = crate::agent_remote::server_for_tests();
    let (fresh_client, _) = fresh.client().unwrap();
    let links = Mutex::new(std::collections::VecDeque::from([
        Arc::clone(&shared),
        Arc::clone(&fresh),
    ]));
    let (settings, fake) = app_with(probe_ok());
    let local = scratch("lsp-reconnect-local");
    let mut app = App::new_with_root(&local);
    app.remote.transport = fake;
    app.remote.hosts = settings.remote.hosts.clone();
    app.remote.open_files = open_host_files_on_connection;
    app.remote.cache_base = Some(scratch("lsp-reconnect-cache"));
    app.remote.linker = Some(Arc::new(move |_, _, _| {
        Ok(Some(
            links
                .lock()
                .unwrap()
                .pop_front()
                .expect("one server link per connection"),
        ))
    }));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);

    let cache = app.files_root();
    let (log, _messages) = std::sync::mpsc::channel();
    let spawns = Arc::new(AtomicUsize::new(0));
    let mut spawner = fake_spawner(FakeOpts::default(), log, Arc::clone(&spawns));
    let route = Arc::new(Mutex::new(None));
    app.lsp = LspManager::with_spawner(
        LspConfig::defaults(),
        local,
        Box::new(|_, _, _, _| panic!("no local language server")),
    );
    app.lsp.set_remote(
        cache.clone(),
        Box::new({
            let route = Arc::clone(&route);
            move |id, argv, cwd, events| {
                *route.lock().unwrap() = Some((id, events.clone()));
                spawner(id, argv, cwd, events)
            }
        }),
    );
    app.open_file(cache.join("src/main.rs"));
    wait_until(&mut app, "the language server did not start", |app| {
        app.lsp
            .status()
            .iter()
            .any(|status| status.state == ServerState::Running)
    });

    old_client.stop().unwrap();
    let since = Instant::now();
    while !old_client.is_closed() {
        assert!(since.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    let (id, events) = route.lock().unwrap().clone().unwrap();
    events
        .send((
            id,
            robotou_lsp::client::Incoming::Closed {
                reason: "the connection ended".into(),
            },
        ))
        .unwrap();
    app.poll_lsp();
    assert!(matches!(app.lsp.status()[0].state, ServerState::Failed(_)));

    wait_until(
        &mut app,
        "the connection did not come back by itself",
        |app| {
            app.remote.connection.as_ref().is_some_and(|connection| {
                matches!(connection.state(), ConnectionState::Connected(_))
                    && connection.generation() == 2
            })
        },
    );

    assert!(Arc::ptr_eq(
        &shared,
        &app.remote.connection.as_ref().unwrap().link().unwrap()
    ));
    wait_until(&mut app, "the language server did not restart", |app| {
        app.lsp
            .status()
            .iter()
            .any(|status| status.state == ServerState::Running)
    });
    assert_eq!(spawns.load(Ordering::SeqCst), 2);
    app.lsp.shutdown_all();
    fresh_client.stop().unwrap();
}

#[test]
fn closing_a_workspace_cancels_a_connection_check_started_by_its_files() {
    struct Held {
        runs: AtomicUsize,
        started: std::sync::mpsc::Sender<()>,
        finished: std::sync::mpsc::Sender<bool>,
        release: AtomicBool,
    }

    impl Transport for Held {
        fn run(
            &self,
            _destination: &str,
            _remote_command: &str,
            _timeout: Duration,
            cancel: &AtomicBool,
        ) -> Result<RunOutput, SshError> {
            if self.runs.fetch_add(1, Ordering::SeqCst) > 0 {
                self.started.send(()).unwrap();
                while !cancel.load(Ordering::SeqCst) && !self.release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                self.finished.send(cancel.load(Ordering::SeqCst)).unwrap();
                return Err(SshError::Unreachable("offline".into()));
            }
            probe_ok()
        }
    }

    new_host("close-cancels-file-check");
    let (started, start) = std::sync::mpsc::channel();
    let (finished, finish) = std::sync::mpsc::channel();
    let ssh = Arc::new(Held {
        runs: AtomicUsize::new(0),
        started,
        finished,
        release: AtomicBool::new(false),
    });
    let mut app = remote_workspace_app_with(
        &scratch("close-cancels-file-check-local"),
        &scratch("close-cancels-file-check-cache"),
        ssh.clone(),
    );
    app.remote_check_connection();
    start.recv_timeout(Duration::from_secs(2)).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none(), "close was accepted");
    ssh.release.store(true, Ordering::SeqCst);
    assert!(
        finish.recv_timeout(Duration::from_secs(2)).unwrap(),
        "the file-triggered attempt was not cancelled"
    );
}

#[test]
fn remote_open_shows_the_hosts_tree_and_close_brings_back_the_local_one() {
    new_host("tree");
    let local = scratch("local-a");
    std::fs::write(local.join("local.txt"), "").unwrap();
    let cache = scratch("cache-a");
    let (_, fake) = app_with(probe_ok());
    let mut app = remote_workspace_app_with(&local, &cache, fake.clone());
    let cache_root = cache.join("dev").join("home").join("deb").join("p");
    assert_eq!(app.files_root(), cache_root);
    assert_eq!(app.local_root(), local, "new terminals still start locally");

    // The session keeps the local tree.
    let files_state = app
        .capture()
        .panes
        .into_iter()
        .find(|p| p.id == app.docks.files)
        .unwrap()
        .state;
    assert_eq!(files_state["root"], local.to_string_lossy().as_ref());

    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none());
    assert_eq!(app.files_root(), local);
    assert!(app.remote.connection.is_some(), "the connection stays");
    let runs = fake.destinations.lock().unwrap().len();
    let connection = app.remote.connection.as_mut().unwrap();
    connection.reconnect();
    connection.poll_at(Instant::now() + Duration::from_secs(3600));
    assert_eq!(fake.destinations.lock().unwrap().len(), runs);
}

#[test]
fn gate_review_loading_a_local_session_does_not_fetch_host_bytes_over_its_files() {
    let (host, mut app) = test_workspace("local-session");
    let other = scratch("loaded-local-session");
    std::fs::create_dir_all(other.join("src")).unwrap();
    let file = other.join("src/main.rs");
    std::fs::write(&file, "ONLY IN THE LOCAL PROJECT\r\n").unwrap();

    app.apply_session(App::new_with_root(&other).capture());
    let (ok, text) = agent_call(
        &mut app,
        "read_file",
        serde_json::json!({"path":"src/main.rs"}),
    );
    assert!(ok, "{text}");
    assert!(app.remote.workspace.is_none());
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "ONLY IN THE LOCAL PROJECT\r\n"
    );
    assert!(host.fetches.lock().unwrap().is_empty());
    assert!(text.contains("ONLY IN THE LOCAL PROJECT"));
}

#[test]
fn open_folder_in_a_remote_workspace_stays_on_the_host() {
    new_host("open-folder");
    let mut app = remote_workspace_app(&scratch("local-of"), &scratch("cache-of"));
    app.execute("workspace.open_prompt", Vec::new()).unwrap();
    assert_eq!(cmdline_text(&app), "remote open dev /home/deb/");
}

#[test]
fn open_local_folder_in_a_remote_workspace_starts_beside_the_local_root() {
    new_host("open-local-folder");
    let local = scratch("local-olf");
    let mut app = remote_workspace_app(&local, &scratch("cache-olf"));
    app.execute("workspace.open_local_prompt", Vec::new())
        .unwrap();
    let root = crate::workspaces::strip_verbatim(local.canonicalize().unwrap());
    let mut parent = crate::workspaces::tilde(root.parent().unwrap());
    if !parent.ends_with('/') {
        parent.push('/');
    }
    assert_eq!(cmdline_text(&app), format!("workspace open {parent}"));

    app.open_menu(0);
    let Mode::Context(file) = &app.mode else {
        panic!("no File menu")
    };
    assert_eq!(file.items[0].label, "Open local folder…");
    assert_eq!(
        file.items[0].command.as_str(),
        "workspace.open_local_prompt"
    );
    assert_eq!(file.items[1].label, "Open folder on dev…");
    assert_eq!(file.items[1].command.as_str(), "workspace.open_prompt");

    app.open_menu(6);
    let Mode::Context(sessions) = &app.mode else {
        panic!("no Sessions menu")
    };
    assert_eq!(sessions.items[1].label, "Open local folder…");
    assert_eq!(sessions.items[2].label, "Open folder on dev…");

    app.open_workspace_picker();
    let Mode::Workspaces(state) = &app.mode else {
        panic!("no workspace picker")
    };
    let labels: Vec<_> = state
        .choices
        .iter()
        .map(crate::workspaces::Choice::label)
        .collect();
    assert!(!labels.is_empty());
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert_eq!(cmdline_text(&app), format!("workspace open {parent}"));
}

#[test]
fn ssh_workspace_keeps_v0105_file_and_sessions_menu_letters_stable() {
    fn key(app: &mut App, menu: usize, command: &str) -> String {
        app.open_menu(menu);
        let Mode::Context(open) = &app.mode else {
            panic!("menu {menu} did not open")
        };
        open.items
            .iter()
            .find(|item| item.command.as_str() == command)
            .unwrap_or_else(|| panic!("{command} is missing from menu {menu}"))
            .key
            .clone()
    }

    new_host("stable-menu-letters");
    let local = scratch("stable-menu-local");
    let mut plain = App::new_with_root(&local);
    let mut ssh = remote_workspace_app(&local, &scratch("stable-menu-cache"));
    for (menu, expected) in [
        (
            0,
            &[
                ("workspace.open_local_prompt", "o"),
                ("file.open_prompt", "p"),
                ("remote.open", "c"),
                ("editor.save", "s"),
                ("app.settings", "e"),
                ("app.detach", "d"),
                ("app.quit", "q"),
            ][..],
        ),
        (
            6,
            &[
                ("workspace.pick", "r"),
                ("session.prev", "p"),
                ("session.next", "n"),
                #[cfg(any(target_os = "linux", windows))]
                ("session.popout", "s"),
                ("session.activity", "w"),
                #[cfg(target_os = "linux")]
                ("session.connections", "c"),
                ("sessions.open", "i"),
            ][..],
        ),
    ] {
        for (command, letter) in expected {
            assert_eq!(key(&mut plain, menu, command), *letter, "plain {command}");
            assert_eq!(key(&mut ssh, menu, command), *letter, "SSH {command}");
        }
    }
    for letter in ['e', 'm'] {
        ssh.open_menu(6);
        ssh.handle_key(KeyEvent::new(KeyCode::Char(letter), KeyModifiers::NONE));
        assert!(matches!(ssh.mode, Mode::Workspaces(_)));
    }
    let host = key(&mut ssh, 0, "workspace.open_prompt");
    assert!(!host.is_empty());
    assert_ne!(host, "p", "the optional host entry uses a leftover letter");
}

#[test]
fn open_local_folder_falls_back_to_home_when_the_local_root_is_missing() {
    new_host("open-local-home");
    let target = scratch("local-home-missing-target");
    let local = target.with_file_name("local-home-missing-link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &local).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&target, &local).unwrap();
    let mut app = remote_workspace_app(&local, &scratch("cache-home-missing"));
    // Remove only the alias after its pane is parked. The open target folder remains intact,
    // which is also valid on Windows where an open directory cannot be removed.
    #[cfg(unix)]
    std::fs::remove_file(&local).unwrap();
    #[cfg(windows)]
    std::fs::remove_dir(&local).unwrap();
    assert_eq!(app.local_root(), local);
    app.execute("workspace.open_local_prompt", Vec::new())
        .unwrap();
    assert_eq!(cmdline_text(&app), "workspace open ~/");
}

#[test]
fn opening_local_from_a_connected_named_session_parks_its_ssh_workspace() {
    const CHILD: &str = "ROBOTOU_NAMED_SSH_TO_LOCAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(
                "remote_tests::opening_local_from_a_connected_named_session_parks_its_ssh_workspace",
            )
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    let (_host, mut app) = test_workspace("named-connected-to-local");
    let local = app.local_root();
    let local_session = crate::workspaces::session_for_folder(&crate::workspaces::strip_verbatim(
        local.canonicalize().unwrap(),
    ));
    app.execute("session.save", vec!["kept-ssh".into()])
        .unwrap();
    let mut desk = crate::desk::Desk::default();
    desk.sync(&mut app);

    let remote_lock = app.session_lock.take();
    app.execute("workspace.open", vec![local.to_string_lossy().into_owned()])
        .unwrap();
    assert!(app.switch_to.is_none(), "a failed save cancels the switch");
    assert!(
        crate::workspaces::SessionLock::acquire(&local_session).is_ok(),
        "a cancelled named-session switch releases its newly acquired local lock"
    );
    app.session_lock = remote_lock;
    app.execute("workspace.open", vec![local.to_string_lossy().into_owned()])
        .unwrap();
    assert!(desk.poll(&mut app));
    assert_ne!(app.session_name, "kept-ssh");
    assert!(app.remote.workspace.is_none());
    assert!(app.desk.tabs.iter().any(|tab| tab.name == "kept-ssh"));

    app.session_load("kept-ssh").unwrap();
    assert!(desk.poll(&mut app));
    assert!(app.remote.workspace.is_some());
    assert_eq!(app.session_name, "kept-ssh");
    let saved = robotou_core::session::load_session(
        &robotou_core::session::session_path("kept-ssh").unwrap(),
    )
    .unwrap();
    assert_eq!(saved.reopen.as_ref().unwrap().target, "dev");
    assert_eq!(saved.reopen.as_ref().unwrap().root, "/home/deb/p");

    app.execute("remote.close", Vec::new()).unwrap();
    assert!(
        app.remote.workspace.is_none(),
        "a named session closes its own SSH workspace"
    );
    assert_eq!(app.session_name, "kept-ssh");
    assert!(
        crate::workspaces::SessionLock::acquire(&local_session).is_err(),
        "the live local-folder tab keeps its session lock"
    );

    app.execute("remote.close", Vec::new()).unwrap();
    assert_eq!(message(&app), "no remote workspace is open");
    assert!(
        app.desk.request.is_none(),
        "an idle remote close does not switch to the local-folder tab"
    );
    assert_eq!(app.session_name, "kept-ssh");
}

#[test]
fn opening_the_local_folder_uses_its_lock_held_behind_the_host() {
    const CHILD: &str = "ROBOTOU_OPEN_HELD_LOCAL_LOCK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::opening_the_local_folder_uses_its_lock_held_behind_the_host")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    new_host("open-held-local-lock");
    let local = scratch("open-held-local-lock-local");
    let mut app = App::new_with_root(&local);
    let (configured, transport) = app_with(probe_ok());
    app.remote.transport = transport;
    app.remote.hosts = configured.remote.hosts;
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("open-held-local-lock-cache"));
    let local_session = crate::workspaces::session_for_folder(&crate::workspaces::strip_verbatim(
        local.canonicalize().unwrap(),
    ));
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&local_session).unwrap();
    app.persist = true;
    app.session_name = local_session.clone();
    app.session_lock = Some(lock);
    app.save_now().unwrap();

    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    let remote_session = app.session_name.clone();
    assert_eq!(
        app.session_before_host.as_deref(),
        Some(local_session.as_str())
    );
    assert!(app.session_before_host_lock.is_some());
    let mut desk = crate::desk::Desk::default();
    desk.sync(&mut app);

    app.execute("workspace.open", vec![local.to_string_lossy().into_owned()])
        .unwrap();
    assert!(
        app.switch_to.is_some(),
        "the held lock must open its local session in another tab; status: {:?}",
        message(&app)
    );
    assert!(app.session_before_host.is_none());
    assert!(
        crate::workspaces::SessionLock::acquire(&local_session).is_err(),
        "the unconsumed switch still owns the transferred lock"
    );
    assert!(desk.poll(&mut app));
    assert_eq!(app.session_name, local_session);
    assert_eq!(app.files_root(), local);
    assert_eq!(app.desk.tabs.len(), 2);
    assert!(app.session_before_host.is_none());

    app.execute("session.prev", Vec::new()).unwrap();
    assert!(desk.poll(&mut app));
    assert_eq!(app.session_name, remote_session);
    assert!(app.remote.workspace.is_some());
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(desk.poll(&mut app), "close focuses the live local session");
    assert_eq!(app.session_name, local_session);
    assert_eq!(app.files_root(), local);
    app.execute("session.next", Vec::new()).unwrap();
    assert!(desk.poll(&mut app));
    assert_eq!(app.session_name, remote_session);
    assert!(
        app.remote.workspace.is_some(),
        "the SSH workspace stayed live"
    );
}

#[cfg(unix)]
#[test]
fn opening_a_symlink_root_by_its_real_path_uses_the_held_session() {
    const CHILD: &str = "ROBOTOU_OPEN_SYMLINK_ROOT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::opening_a_symlink_root_by_its_real_path_uses_the_held_session")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    for action in ["disconnect", "remote-close", "closed-tab"] {
        new_host(&format!("open-symlink-root-{action}"));
        let real = scratch(&format!("open-symlink-root-real-{action}"));
        let link = real.with_file_name(format!("open-symlink-root-link-{action}"));
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut app = App::new_with_root(&link);
        let (configured, transport) = app_with(probe_ok());
        app.remote.transport = transport;
        app.remote.hosts = configured.remote.hosts;
        app.remote.open_files = open_host_files;
        app.remote.cache_base = Some(scratch(&format!("open-symlink-root-cache-{action}")));
        let local_session = crate::workspaces::session_for_folder(&link);
        let real_session = crate::workspaces::session_for_folder(&real);
        assert_ne!(local_session, real_session);
        let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&local_session).unwrap();
        let lock_id = lock.id.clone();
        app.persist = true;
        app.session_name = local_session.clone();
        app.session_lock = Some(lock);
        app.save_now().unwrap();

        app.execute("remote.open", vec!["dev".into()]).unwrap();
        settle(&mut app);
        let remote_session = app.session_name.clone();
        let mut desk = crate::desk::Desk::default();
        desk.sync(&mut app);
        app.execute("workspace.open", vec![real.to_string_lossy().into_owned()])
            .unwrap();
        assert!(desk.poll(&mut app));
        assert_eq!(app.session_name, local_session, "{action}");
        assert_eq!(app.session_lock.as_ref().unwrap().id, lock_id, "{action}");
        assert_eq!(app.desk.tabs.len(), 2, "the folder has only one session");
        assert!(app.session_before_host.is_none());
        assert!(
            crate::workspaces::SessionLock::acquire(&real_session).is_ok(),
            "no second lock is taken for the real-path spelling"
        );

        if action == "closed-tab" {
            assert!(desk.resume(&mut app), "close X and resume SSH");
        } else {
            app.execute("session.prev", Vec::new()).unwrap();
            assert!(desk.poll(&mut app));
        }
        assert_eq!(app.session_name, remote_session, "{action}");
        match action {
            "disconnect" => app.ssh_disconnect(),
            "remote-close" | "closed-tab" => app.execute("remote.close", Vec::new()).unwrap(),
            _ => unreachable!(),
        }
        if action != "closed-tab" {
            assert!(desk.poll(&mut app), "{action} focuses live X");
        }
        assert_eq!(app.session_name, local_session, "{action}");
        assert_eq!(app.session_lock.as_ref().unwrap().id, lock_id, "{action}");
        assert!(app.remote.workspace.is_none(), "{action}");
        assert!(crate::workspaces::SessionLock::acquire(&local_session).is_err());
    }
}

#[cfg(unix)]
#[test]
fn opening_an_alias_reuses_its_live_saved_or_busy_session() {
    const CHILD: &str = "ROBOTOU_OPEN_LOCAL_ALIAS_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::opening_an_alias_reuses_its_live_saved_or_busy_session")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    for case in ["live-link", "live-real", "saved", "recent", "busy"] {
        let real = scratch(&format!("open-local-alias-{case}-real"));
        let link = real.with_file_name(format!("open-local-alias-{case}-link"));
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::fs::write(link.join("saved-layout.txt"), case).unwrap();
        let alias_session = crate::workspaces::session_for_folder(&link);
        let real_session = crate::workspaces::session_for_folder(&real);
        let unrelated = scratch(&format!("open-local-alias-{case}-other"));
        let unrelated_session = crate::workspaces::session_for_folder(&unrelated);

        let mut x = App::new_with_root(&link);
        let (_, x_lock) = crate::workspaces::SessionLock::acquire_resolved(&alias_session).unwrap();
        x.persist = true;
        x.session_name = alias_session.clone();
        x.session_lock = Some(x_lock);
        x.save_now().unwrap();

        let mut y = App::new_with_root(&unrelated);
        let (_, y_lock) =
            crate::workspaces::SessionLock::acquire_resolved(&unrelated_session).unwrap();
        y.persist = true;
        y.session_name = unrelated_session.clone();
        y.session_lock = Some(y_lock);
        y.desk.id = 10;
        let mut desk = crate::desk::Desk::default();
        match case {
            "live-link" | "live-real" => {
                x.desk.id = 20;
                desk.park_for_test(x);
                desk.sync(&mut y);
                let requested = if case == "live-real" { &real } else { &link };
                y.execute(
                    "workspace.open",
                    vec![requested.to_string_lossy().into_owned()],
                )
                .unwrap();
                assert!(desk.poll(&mut y), "opening {case} focuses live X");
                assert_eq!(y.session_name, alias_session);
                assert!(crate::workspaces::same_folder(&y.files_root(), &real));
                assert_eq!(y.desk.tabs.len(), 2, "no second X session was opened");
            }
            "saved" | "recent" => {
                drop(x);
                desk.sync(&mut y);
                if case == "recent" {
                    y.pick_workspace(crate::workspaces::Choice::Recent {
                        place: crate::workspaces::Place::Local(link.clone()),
                        current: false,
                        metadata: None,
                    });
                } else {
                    y.execute("workspace.open", vec![link.to_string_lossy().into_owned()])
                        .unwrap();
                }
                assert!(desk.poll(&mut y));
                assert_eq!(y.session_name, alias_session);
                assert_eq!(y.files_root(), link, "the saved alias layout was restored");
                assert_eq!(y.desk.tabs.len(), 2);
            }
            "busy" => {
                drop(x);
                let owner = crate::workspaces::SessionLock::acquire(&alias_session).unwrap();
                desk.sync(&mut y);
                y.execute("workspace.open", vec![link.to_string_lossy().into_owned()])
                    .unwrap();
                assert_eq!(y.session_name, unrelated_session);
                assert!(y.switch_to.is_none());
                assert!(
                    message(&y).contains(&format!("session {alias_session} is open")),
                    "the alias owner is reported: {:?}",
                    message(&y)
                );
                assert_eq!(y.desk.tabs.len(), 1, "no second X session was opened");
                assert!(crate::workspaces::SessionLock::acquire(&real_session).is_ok());
                drop(owner);
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn closing_remote_reacquires_the_local_lock_after_its_tab_is_closed() {
    const CHILD: &str = "ROBOTOU_CLOSE_REMOTE_REACQUIRES_LOCAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::closing_remote_reacquires_the_local_lock_after_its_tab_is_closed")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    new_host("close-remote-reacquires-local");
    let local = scratch("close-remote-reacquires-local-root");
    let mut app = App::new_with_root(&local);
    let (configured, transport) = app_with(probe_ok());
    app.remote.transport = transport;
    app.remote.hosts = configured.remote.hosts;
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("close-remote-reacquires-local-cache"));
    let local_session = crate::workspaces::session_for_folder(&crate::workspaces::strip_verbatim(
        local.canonicalize().unwrap(),
    ));
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&local_session).unwrap();
    app.persist = true;
    app.session_name = local_session.clone();
    app.session_lock = Some(lock);
    app.save_now().unwrap();

    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    let mut desk = crate::desk::Desk::default();
    desk.sync(&mut app);
    app.execute("workspace.open", vec![local.to_string_lossy().into_owned()])
        .unwrap();
    assert!(desk.poll(&mut app));
    assert_eq!(app.session_name, local_session);

    assert!(desk.resume(&mut app), "close X and resume the SSH tab");
    assert!(app.remote.workspace.is_some());
    assert!(
        crate::workspaces::SessionLock::acquire(&local_session).is_ok(),
        "the closed X tab released its lock"
    );

    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none());
    assert_eq!(app.session_name, local_session);
    assert!(
        crate::workspaces::SessionLock::acquire(&local_session).is_err(),
        "the app must reacquire X's lock before returning to it"
    );
}

fn rerun_ssh_slot_test_with_isolated_home(test: &str) -> bool {
    const CHILD: &str = "ROBOTOU_SSH_SLOT_ISOLATED_HOME_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let home = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .arg(test)
        .args(["--exact", "--nocapture"])
        .env(CHILD, "1")
        .env(robotou_core::config::HOME_ENV, home.path())
        .status()
        .unwrap();
    assert!(status.success(), "isolated regression ended {status}");
    true
}

fn isolate_ssh_slot_data() -> crate::workspaces::TestDataDir {
    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    crate::workspaces::test_data_dir(&data)
}

fn ssh_slot_with_local_folder_tab(tag: &str) -> (App, crate::desk::Desk, String, String) {
    new_host(tag);
    let local = scratch(&format!("{tag}-local"));
    let mut app = App::new_with_root(&local);
    let (_, transport) = app_with(probe_ok());
    app.remote.transport = transport;
    app.remote.hosts = robotou_remote::hosts::profiles_from_toml(
        "[[remote.hosts]]\nid='dev'\ndestination='deb@dev'\nroot='/home/deb/p'\n\
         [[remote.hosts]]\nid='beta'\ndestination='user@beta'\nroot='/home/deb/p'\n",
    )
    .unwrap();
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch(&format!("{tag}-cache")));
    let local_session = crate::workspaces::session_for_folder(&crate::workspaces::strip_verbatim(
        local.canonicalize().unwrap(),
    ));
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&local_session).unwrap();
    app.persist = true;
    app.session_name = local_session.clone();
    app.session_lock = Some(lock);
    app.save_now().unwrap();

    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    let ssh_session = app.session_name.clone();
    let mut desk = crate::desk::Desk::default();
    desk.sync(&mut app);
    app.execute("workspace.open", vec![local.to_string_lossy().into_owned()])
        .unwrap();
    assert!(desk.poll(&mut app));
    assert_eq!(app.session_name, local_session);
    app.execute("session.prev", Vec::new()).unwrap();
    assert!(desk.poll(&mut app));
    assert_eq!(app.session_name, ssh_session);
    (app, desk, local_session, ssh_session)
}

#[test]
fn ssh_disconnect_completes_with_the_local_folder_tab_live_or_closed() {
    if rerun_ssh_slot_test_with_isolated_home(
        "remote_tests::ssh_disconnect_completes_with_the_local_folder_tab_live_or_closed",
    ) {
        return;
    }
    let _data = isolate_ssh_slot_data();

    for local_live in [true, false] {
        let tag = format!("disconnect-local-tab-{local_live}");
        let (mut app, mut desk, local_session, ssh_session) = ssh_slot_with_local_folder_tab(&tag);
        if !local_live {
            app.execute("session.next", Vec::new()).unwrap();
            assert!(desk.poll(&mut app));
            assert!(desk.resume(&mut app), "close X and resume A");
        }

        app.ssh_disconnect();
        assert!(app.remote.connection.is_none(), "host A remained connected");
        assert!(app.remote.workspace.is_none(), "host A remained open");
        if local_live {
            assert_eq!(app.session_name, ssh_session, "the SSH slot kept its name");
            assert!(app.session_reopen.is_some(), "the SSH slot can reopen A");
            assert!(desk.poll(&mut app), "disconnect focuses live X");
            assert_eq!(app.session_name, local_session);
            assert_eq!(app.desk.tabs.len(), 2);

            app.execute("session.prev", Vec::new()).unwrap();
            assert!(desk.poll(&mut app), "return to the disconnected SSH slot");
            assert_eq!(app.session_name, ssh_session);
            let lock_id = app.session_lock.as_ref().unwrap().id.clone();
            app.execute("remote.open", vec!["dev".into()]).unwrap();
            settle(&mut app);
            assert!(app.remote.workspace.is_some(), "A did not reopen");
            assert_eq!(app.session_name, ssh_session);
            assert_eq!(app.session_lock.as_ref().unwrap().id, lock_id);
            assert_eq!(
                app.session_place,
                Some(("dev".into(), "/home/deb/p".into()))
            );
        } else {
            assert_eq!(app.session_name, local_session);
            assert!(app.session_reopen.is_none());
        }
    }
}

#[test]
fn opening_another_host_completes_with_the_local_folder_tab_live_or_closed() {
    if rerun_ssh_slot_test_with_isolated_home(
        "remote_tests::opening_another_host_completes_with_the_local_folder_tab_live_or_closed",
    ) {
        return;
    }
    let _data = isolate_ssh_slot_data();

    for local_live in [true, false] {
        let tag = format!("replace-host-local-tab-{local_live}");
        let (mut app, mut desk, local_session, ssh_session) = ssh_slot_with_local_folder_tab(&tag);
        let local_root = app.local_root().canonicalize().unwrap();
        if !local_live {
            app.execute("session.next", Vec::new()).unwrap();
            assert!(desk.poll(&mut app));
            assert!(desk.resume(&mut app), "close X and resume A");
        }

        app.execute("remote.open", vec!["beta".into()]).unwrap();
        settle(&mut app);
        let workspace = app.remote.workspace.as_ref().expect("host B did not open");
        assert_eq!(workspace.destination, "user@beta");
        assert_ne!(app.session_name, local_session, "B did not take X's name");
        assert_ne!(app.session_name, ssh_session, "B did not keep A's name");
        if local_live {
            let beta_session = app.session_name.clone();
            assert!(app
                .session_lock
                .as_ref()
                .is_some_and(|lock| lock.owns(&beta_session)));
            assert_eq!(
                app.session_place,
                Some(("beta".into(), "/home/deb/p".into()))
            );
            assert!(
                crate::workspaces::SessionLock::acquire(&ssh_session).is_ok(),
                "nothing uses A's lock after B replaces it"
            );
            let saved_a = robotou_core::session::load_session(
                &robotou_core::session::session_path(&ssh_session).unwrap(),
            )
            .unwrap();
            assert_eq!(saved_a.reopen.as_ref().unwrap().target, "dev");
            assert_eq!(saved_a.reopen.as_ref().unwrap().root, "/home/deb/p");
            app.save_now().unwrap();

            assert_eq!(app.desk.tabs.len(), 2, "no duplicate X tab was made");
            assert!(crate::workspaces::SessionLock::acquire(&local_session).is_err());
            app.execute("remote.close", Vec::new()).unwrap();
            assert!(desk.poll(&mut app), "closing B focuses live X");
            assert_eq!(app.session_name, local_session);
            assert!(crate::workspaces::same_folder(
                &app.files_root(),
                &local_root
            ));
            app.save_now().unwrap();

            let saved_a = robotou_core::session::load_session(
                &robotou_core::session::session_path(&ssh_session).unwrap(),
            )
            .unwrap();
            assert_eq!(saved_a.reopen.as_ref().unwrap().target, "dev");
            assert_eq!(saved_a.reopen.as_ref().unwrap().root, "/home/deb/p");
            let saved_x = robotou_core::session::load_session(
                &robotou_core::session::session_path(&local_session).unwrap(),
            )
            .unwrap();
            assert!(saved_x.reopen.is_none());
            let files = saved_x
                .panes
                .iter()
                .find(|pane| pane.kind == robotou_core::PaneKind::Files)
                .unwrap();
            let saved_root = PathBuf::from(files.state["root"].as_str().unwrap());
            assert!(crate::workspaces::same_folder(&saved_root, &local_root));
            let saved_b = robotou_core::session::load_session(
                &robotou_core::session::session_path(&beta_session).unwrap(),
            )
            .unwrap();
            assert_eq!(saved_b.reopen.as_ref().unwrap().target, "beta");
            assert_eq!(saved_b.reopen.as_ref().unwrap().root, "/home/deb/p");
            assert!(crate::workspaces::SessionLock::acquire(&beta_session).is_err());
        } else {
            assert_eq!(app.desk.tabs.len(), 1);
        }
    }
}

#[test]
fn failed_host_replacement_leaves_the_ssh_slot_able_to_reopen_its_host() {
    if rerun_ssh_slot_test_with_isolated_home(
        "remote_tests::failed_host_replacement_leaves_the_ssh_slot_able_to_reopen_its_host",
    ) {
        return;
    }
    let _data = isolate_ssh_slot_data();
    let (mut app, _desk, _local_session, ssh_session) =
        ssh_slot_with_local_folder_tab("failed-replace-host-local-tab");
    let lock_id = app.session_lock.as_ref().unwrap().id.clone();
    app.remote.transport = Arc::new(FakeSsh {
        answer: Err(SshError::Failed("refused".into())),
        destinations: Mutex::new(Vec::new()),
    });

    app.execute("remote.open", vec!["beta".into()]).unwrap();
    settle(&mut app);
    assert!(app.remote.workspace.is_none(), "B unexpectedly opened");
    assert_eq!(app.session_name, ssh_session);
    assert_eq!(app.session_lock.as_ref().unwrap().id, lock_id);
    assert!(app.session_reopen.is_some());

    app.remote.transport = Arc::new(FakeSsh {
        answer: probe_ok(),
        destinations: Mutex::new(Vec::new()),
    });
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    assert!(app.remote.workspace.is_some(), "A did not reopen");
    assert_eq!(app.session_name, ssh_session);
    assert_eq!(app.session_lock.as_ref().unwrap().id, lock_id);
}

#[test]
fn closing_remote_keeps_ssh_open_when_another_process_owns_the_local_session() {
    const CHILD: &str = "ROBOTOU_CLOSE_REMOTE_BUSY_LOCAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(
                "remote_tests::closing_remote_keeps_ssh_open_when_another_process_owns_the_local_session",
            )
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    new_host("close-remote-busy-local");
    let local = scratch("close-remote-busy-local-root");
    let mut app = App::new_with_root(&local);
    let (configured, transport) = app_with(probe_ok());
    app.remote.transport = transport;
    app.remote.hosts = configured.remote.hosts;
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("close-remote-busy-local-cache"));
    let local_session = crate::workspaces::session_for_folder(&crate::workspaces::strip_verbatim(
        local.canonicalize().unwrap(),
    ));
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&local_session).unwrap();
    app.persist = true;
    app.session_name = local_session.clone();
    app.session_lock = Some(lock);
    app.save_now().unwrap();

    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    let remote_session = app.session_name.clone();
    let mut desk = crate::desk::Desk::default();
    desk.sync(&mut app);
    app.execute("workspace.open", vec![local.to_string_lossy().into_owned()])
        .unwrap();
    assert!(desk.poll(&mut app));
    assert!(desk.resume(&mut app), "close X and resume the SSH tab");
    let busy = crate::workspaces::SessionLock::acquire(&local_session).unwrap();

    app.execute("remote.close", Vec::new()).unwrap();
    assert!(
        app.remote.workspace.is_some(),
        "a busy X must leave the remote workspace intact"
    );
    assert_eq!(app.session_name, remote_session);
    assert!(
        message(&app).contains(&format!("session {local_session} is open")),
        "the existing busy-session message is preserved: {:?}",
        message(&app)
    );
    drop(busy);
}

#[cfg(unix)]
#[test]
fn damaged_or_rootless_alias_session_never_lets_remote_close_use_another_name() {
    const CHILD: &str = "ROBOTOU_CLOSE_REMOTE_UNRESOLVED_ALIAS_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(
                "remote_tests::damaged_or_rootless_alias_session_never_lets_remote_close_use_another_name",
            )
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(status.success(), "isolated regression ended {status}");
        return;
    }

    let data = robotou_core::config::data_dir().unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let _data = crate::workspaces::test_data_dir(&data);
    for damaged in [true, false] {
        for busy in [true, false] {
            let tag = format!("close-unresolved-alias-{damaged}-{busy}");
            new_host(&tag);
            let real = scratch(&format!("{tag}-real"));
            let link = real.with_file_name(format!("{tag}-link"));
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let mut app = App::new_with_root(&link);
            let (configured, transport) = app_with(probe_ok());
            app.remote.transport = transport;
            app.remote.hosts = configured.remote.hosts;
            app.remote.open_files = open_host_files;
            app.remote.cache_base = Some(scratch(&format!("{tag}-cache")));
            let alias_session = crate::workspaces::session_for_folder(&link);
            let real_session = crate::workspaces::session_for_folder(&real);
            assert_ne!(alias_session, real_session);
            let (_, lock) =
                crate::workspaces::SessionLock::acquire_resolved(&alias_session).unwrap();
            app.persist = true;
            app.session_name = alias_session.clone();
            app.session_lock = Some(lock);
            app.save_now().unwrap();

            app.execute("remote.open", vec!["dev".into()]).unwrap();
            settle(&mut app);
            let remote_session = app.session_name.clone();
            let mut desk = crate::desk::Desk::default();
            desk.sync(&mut app);
            app.execute("workspace.open", vec![link.to_string_lossy().into_owned()])
                .unwrap();
            assert!(desk.poll(&mut app));
            assert!(desk.resume(&mut app), "close the local tab and resume SSH");
            assert_eq!(app.session_name, remote_session);
            let alias_path = robotou_core::session::session_path(&alias_session).unwrap();
            if damaged {
                std::fs::write(&alias_path, b"not a session").unwrap();
            } else {
                let mut file: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&alias_path).unwrap()).unwrap();
                file["panes"].as_array_mut().unwrap().retain(|pane| {
                    pane.get("kind") != Some(&serde_json::json!(robotou_core::PaneKind::Files))
                });
                std::fs::write(&alias_path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
            }
            let owner =
                busy.then(|| crate::workspaces::SessionLock::acquire(&alias_session).unwrap());

            app.execute("remote.close", Vec::new()).unwrap();
            assert!(
                app.remote.workspace.is_some(),
                "unresolved alias must leave SSH intact: damaged={damaged}, busy={busy}"
            );
            assert_eq!(app.session_name, remote_session);
            let notice = message(&app);
            assert!(
                notice.contains("cannot close the remote workspace because the local session could not be prepared"),
                "existing close failure is preserved: {notice:?}"
            );
            if busy {
                assert!(
                    notice.contains(&format!("session {alias_session} is open")),
                    "the alias lock must be reported: {notice:?}"
                );
            }
            assert!(
                robotou_core::session::session_path(&real_session)
                    .unwrap()
                    .try_exists()
                    .is_ok_and(|exists| !exists),
                "no real-path session was created"
            );
            assert!(crate::workspaces::SessionLock::acquire(&real_session).is_ok());
            drop(owner);
        }
    }
}

#[test]
fn files_navigation_stays_at_the_linux_host_root() {
    let _host = new_host("parent-linux");
    let mut app = remote_workspace_app(
        &scratch("parent-linux-local"),
        &scratch("parent-linux-cache"),
    );
    app.remote.open_files = open_host_or_subfolder;
    app.remote_open_at("dev", Some("/home/deb/p/src".into()));
    settle(&mut app);

    settle_files(&mut app);
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT));
    for key in [KeyCode::Home, KeyCode::Backspace, KeyCode::Enter] {
        app.handle_key(KeyEvent::new(key, KeyModifiers::NONE));
    }
    settle(&mut app);
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().root,
        "/home/deb/p/src"
    );
    assert_eq!(app.panes[&app.docks.files].save_state()["selected"], "");
}

#[test]
fn files_navigation_stays_at_the_windows_host_root() {
    const WINDOWS: &str = "robotou-probe-begin\nos=Windows\narch=x86_64\nhome=C:/Users/deb\nshell=cmd.exe\nserver=C:/robotou.exe\nrobotou-probe-end\n";
    fn open_windows_parent_or_child(
        _: Option<Arc<robotou_remote::HostLink>>,
        root: &str,
    ) -> Result<Arc<dyn robotou_remote::RemoteFiles>, String> {
        let parent = HOST.with(|host| host.borrow().clone()).unwrap();
        match root {
            "/C:/Users/deb/p" => Ok(parent),
            "/C:/Users/deb/p/src" => Ok(Arc::new(dir_files(parent.root.join("src")))),
            _ => panic!("unexpected root {root}"),
        }
    }

    new_host("parent-windows");
    let local = scratch("parent-windows-local");
    let mut app = App::new_with_root(&local);
    let fake = Arc::new(FakeSsh {
        answer: Ok(RunOutput {
            status: Some(0),
            stdout: WINDOWS.as_bytes().to_vec(),
            stderr: String::new(),
        }),
        destinations: Mutex::new(Vec::new()),
    });
    app.remote.transport = fake;
    app.remote.hosts = robotou_remote::hosts::profiles_from_toml(
        "[[remote.hosts]]\nid='dev'\nname='Dev box'\ndestination='deb@dev'\nroot='/C:/Users/deb/p/src'\n",
    )
    .unwrap();
    app.remote.open_files = open_windows_parent_or_child;
    app.remote.cache_base = Some(scratch("parent-windows-cache"));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);

    settle_files(&mut app);
    app.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT));
    for key in [KeyCode::Home, KeyCode::Backspace, KeyCode::Enter] {
        app.handle_key(KeyEvent::new(key, KeyModifiers::NONE));
    }
    settle(&mut app);
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().root,
        "/C:/Users/deb/p/src"
    );
    assert_eq!(app.panes[&app.docks.files].save_state()["selected"], "");
}

#[test]
fn a_folder_missing_on_the_host_is_not_opened() {
    let host = new_host("missing");
    std::fs::remove_dir_all(&host.root).unwrap();
    let (mut app, _) = app_with(probe_ok());
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("cache-missing"));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    assert!(app.remote.workspace.is_none());
    let line = status_line(&mut app);
    assert!(
        line.contains("remote workspace not opened: cannot open deb@dev:/home/deb/p"),
        "{line}"
    );
}

fn remote_replace_preview(app: &mut App, text: &str, with: &str) {
    app.execute(
        "project.replace",
        vec![text.into(), "--with".into(), with.into()],
    )
    .unwrap();
    wait_until(app, "the replace preview did not arrive", |app| {
        app.panes
            .values()
            .any(|pane| pane.kind() == robotou_core::PaneKind::Replace)
            && message(app).contains("replacement preview:")
    });
}

fn wait_remote_replace_apply(app: &mut App) {
    wait_until(app, "the replacements did not finish", |app| {
        !app.replace_is_applying()
            && app
                .panes
                .values()
                .find(|pane| pane.kind() == robotou_core::PaneKind::Replace)
                .and_then(|pane| pane.status())
                .is_some_and(|status| status.contains("replace finished:"))
    });
}

fn remote_replace_apply(app: &mut App) {
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    wait_remote_replace_apply(app);
}

fn replace_status(app: &App) -> String {
    app.panes
        .values()
        .find(|pane| pane.kind() == robotou_core::PaneKind::Replace)
        .and_then(|pane| pane.status())
        .unwrap_or_default()
}

fn save_open_alias_while_replace_starts(
    tag: &str,
    hold_save_reply: bool,
) -> (Arc<DirFiles>, App, String) {
    let (host, mut app) = test_workspace(tag);
    std::fs::write(host.root.join("README.md"), "needle\n").unwrap();
    std::fs::create_dir(host.root.join("alias")).unwrap();
    std::fs::hard_link(
        host.root.join("README.md"),
        host.root.join("alias/README.md"),
    )
    .unwrap();
    let alias = app.files_root().join("alias/README.md");
    open_copy(&mut app, &alias);

    host.store_started.store(false, Ordering::SeqCst);
    host.hold_saves.store(true, Ordering::SeqCst);
    host.hold_save_replies
        .store(hold_save_reply, Ordering::SeqCst);
    insert_and_save(&mut app, "saved ");
    wait_until(&mut app, "the alias save did not start", |_| {
        host.store_started.load(Ordering::SeqCst)
    });
    let saved = std::fs::read_to_string(&alias).unwrap();

    *host.hold_fetch_before_read.lock().unwrap() = Some("README.md".into());
    host.fetch_started.store(false, Ordering::SeqCst);
    host.hold_fetches.store(true, Ordering::SeqCst);
    app.execute(
        "project.replace",
        vec!["needle".into(), "--with".into(), "pin".into()],
    )
    .unwrap();
    wait_until(&mut app, "the protected alias was not read", |_| {
        host.fetch_started.load(Ordering::SeqCst)
    });

    host.hold_saves.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the alias was not saved on the host", |_| {
        host_text(&host, "README.md") == saved
    });
    if !hold_save_reply {
        let version = robotou_remote::Version::of(saved.as_bytes(), Some(7));
        wait_until(&mut app, "the alias save answer was not applied", |app| {
            app.remote
                .workspace
                .as_ref()
                .and_then(|ws| ws.copies.entries.get("alias/README.md"))
                .is_some_and(|entry| entry.base == version)
        });
    }

    host.hold_fetch_before_read.lock().unwrap().take();
    host.hold_fetches.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the replace preview did not arrive", |app| {
        app.panes
            .values()
            .any(|pane| pane.kind() == robotou_core::PaneKind::Replace)
            && message(app).contains("replacement preview:")
    });
    (host, app, saved)
}

#[test]
fn a_save_finishing_during_a_remote_preview_protects_its_host_alias() {
    let (host, mut app, saved) =
        save_open_alias_while_replace_starts("replace-saving-alias-preview", false);
    let shown = screen_text(&mut app);
    assert!(
        shown.contains("may be the same host file as alias/README.md"),
        "{shown}"
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert!(!app.replace_is_applying());
    assert_eq!(host_text(&host, "README.md"), saved);
    assert_eq!(host.stores.load(Ordering::SeqCst), 1);
}

#[test]
fn a_save_answer_after_a_remote_preview_protects_its_host_alias_on_apply() {
    let (host, mut app, saved) =
        save_open_alias_while_replace_starts("replace-saving-alias-apply", true);
    let shown = screen_text(&mut app);
    assert!(shown.contains("[x] README.md (1)"), "{shown}");

    host.hold_save_replies.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    let stores = host.stores.load(Ordering::SeqCst);
    remote_replace_apply(&mut app);

    assert_eq!(host_text(&host, "README.md"), saved);
    assert_eq!(host.stores.load(Ordering::SeqCst), stores);
    assert!(replace_status(&app).contains("1 skipped"));
}

#[cfg(unix)]
#[test]
fn a_host_alias_opened_after_the_preview_is_protected_on_apply() {
    let (host, mut app) = test_workspace("replace-alias-opened-later");
    std::fs::write(host.root.join("README.md"), "needle\n").unwrap();
    std::os::unix::fs::symlink(".", host.root.join("alias")).unwrap();
    remote_replace_preview(&mut app, "needle", "pin");
    let alias = app.files_root().join("alias/README.md");
    open_copy(&mut app, &alias);
    let preview = app
        .panes
        .iter()
        .find(|(_, pane)| pane.kind() == robotou_core::PaneKind::Replace)
        .map(|(id, _)| *id)
        .unwrap();
    app.focus_pane(preview);
    remote_replace_apply(&mut app);
    assert_eq!(host_text(&host, "README.md"), "needle\n");
    assert!(replace_status(&app).contains("1 skipped"));
}

#[test]
fn a_remote_regex_preview_does_not_block_the_ui() {
    let (host, mut app) = test_workspace("replace-regex-ui");
    std::fs::write(host.root.join("README.md"), "a".repeat(16 * 1024)).unwrap();
    app.execute(
        "project.replace",
        vec![
            "--regex".into(),
            "a.*b|a".into(),
            "--with".into(),
            "x".into(),
        ],
    )
    .unwrap();

    let start = Instant::now();
    let mut longest = Duration::ZERO;
    while !message(&app).contains("replacement preview:")
        && start.elapsed() < Duration::from_secs(30)
    {
        let before = Instant::now();
        app.tick();
        longest = longest.max(before.elapsed());
        std::thread::sleep(Duration::from_millis(1));
    }

    assert!(
        message(&app).contains("replacement preview:"),
        "the preview did not finish"
    );
    assert!(
        longest < Duration::from_secs(1),
        "the UI waited {longest:?} for replacement computation"
    );
}

#[test]
fn replace_in_files_is_available_on_hosts_and_closed_crlf_files_are_written() {
    let (host, mut app) = test_workspace("replace-closed");
    std::fs::write(
        host.root.join("README.md"),
        "needle one\r\nnone\r\nneedle two\r\n",
    )
    .unwrap();

    app.open_menu(1);
    let Mode::Context(menu) = &app.mode else {
        panic!("the Edit menu did not open");
    };
    assert!(menu
        .items
        .iter()
        .any(|item| item.label == "Replace in files"));
    app.open_palette(">replace");
    let Mode::Palette(palette) = &app.mode else {
        panic!("the palette did not open");
    };
    assert!(palette
        .rows
        .iter()
        .any(|row| row.label == "Replace in files"));
    app.mode = Mode::Normal;

    remote_replace_preview(&mut app, "needle", "pin");
    assert_eq!(
        host_text(&host, "README.md"),
        "needle one\r\nnone\r\nneedle two\r\n"
    );
    remote_replace_apply(&mut app);

    assert_eq!(
        host_text(&host, "README.md"),
        "pin one\r\nnone\r\npin two\r\n"
    );
    assert!(replace_status(&app).contains("1 saved"));

    app.execute("project.replace", Vec::new()).unwrap();
    assert!(matches!(
        &app.mode,
        Mode::Palette(state) if state.query() == "project replace "
    ));
}

#[test]
fn an_open_host_file_is_edited_unsaved_and_one_undo_restores_it() {
    let (host, mut app) = test_workspace("replace-open");
    std::fs::write(host.root.join("README.md"), "plain\n").unwrap();
    let copy = app.files_root().join("README.md");
    open_copy(&mut app, &copy);
    app.execute("editor.insert_text", vec!["needle ".into()])
        .unwrap();

    remote_replace_preview(&mut app, "needle", "pin");
    remote_replace_apply(&mut app);

    assert_eq!(host_text(&host, "README.md"), "plain\n");
    assert_eq!(editor_text(&mut app, &copy), "pin plain\n");
    let editor = app
        .panes
        .iter()
        .find_map(|(id, pane)| (pane.kind() == robotou_core::PaneKind::Editor).then_some(*id))
        .unwrap();
    app.focus_pane(editor);
    app.execute("editor.undo", Vec::new()).unwrap();
    assert_eq!(editor_text(&mut app, &copy), "needle plain\n");
}

#[test]
fn a_host_file_changed_after_the_preview_is_skipped_and_untouched() {
    let (host, mut app) = test_workspace("replace-changed");
    std::fs::write(host.root.join("README.md"), "needle\n").unwrap();

    remote_replace_preview(&mut app, "needle", "pin");
    std::fs::write(host.root.join("README.md"), "theirs\n").unwrap();
    remote_replace_apply(&mut app);

    assert_eq!(host_text(&host, "README.md"), "theirs\n");
    assert!(replace_status(&app).contains("1 skipped"));
}

#[test]
fn a_host_copy_with_unsent_changes_is_left_out_of_the_preview() {
    let (host, mut app) = test_workspace("replace-unsent");
    std::fs::write(host.root.join("README.md"), "needle\n").unwrap();
    let copy = app.files_root().join("README.md");
    open_copy(&mut app, &copy);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.remote
        .workspace
        .as_mut()
        .unwrap()
        .copies
        .entries
        .get_mut("README.md")
        .unwrap()
        .state = crate::remote_files::CopyState::Unsent { why: "test".into() };
    let fetches = host.fetches.lock().unwrap().len();

    remote_replace_preview(&mut app, "needle", "pin");

    assert!(screen_text(&mut app).contains("changes not on the host"));
    let fetched = host.fetches.lock().unwrap();
    assert_eq!(fetched.len(), fetches + 1);
    assert_eq!(fetched.last().map(String::as_str), Some("README.md"));
    assert_eq!(host_text(&host, "README.md"), "needle\n");
}

#[cfg(unix)]
#[test]
fn host_aliases_do_not_bypass_open_or_unsent_copy_protection() {
    let (host, mut app) = test_workspace("replace-host-aliases");
    std::fs::write(host.root.join("README.md"), "open needle\n").unwrap();
    std::fs::write(host.root.join("other.md"), "unsent needle\n").unwrap();
    std::os::unix::fs::symlink("README.md", host.root.join("open-alias.md")).unwrap();
    std::os::unix::fs::symlink("other.md", host.root.join("unsent-alias.md")).unwrap();

    let open_alias = app.files_root().join("open-alias.md");
    open_copy(&mut app, &open_alias);
    app.execute("editor.insert_text", vec!["my ".into()])
        .unwrap();
    let unsent_alias = app.files_root().join("unsent-alias.md");
    open_copy(&mut app, &unsent_alias);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.remote
        .workspace
        .as_mut()
        .unwrap()
        .copies
        .entries
        .get_mut("unsent-alias.md")
        .unwrap()
        .state = crate::remote_files::CopyState::Unsent { why: "test".into() };

    remote_replace_preview(&mut app, "needle", "pin");
    remote_replace_apply(&mut app);

    assert_eq!(editor_text(&mut app, &open_alias), "my open pin\n");
    assert_eq!(host_text(&host, "README.md"), "open needle\n");
    assert_eq!(host_text(&host, "other.md"), "unsent needle\n");
}

#[cfg(unix)]
#[test]
fn an_open_host_alias_is_protected_while_it_is_fetched_again() {
    let (host, mut app) = test_workspace("replace-busy-alias");
    std::fs::write(host.root.join("README.md"), "needle\n").unwrap();
    std::os::unix::fs::symlink("README.md", host.root.join("alias.md")).unwrap();
    let alias = app.files_root().join("alias.md");
    open_copy(&mut app, &alias);

    host.fetch_started.store(false, Ordering::SeqCst);
    host.hold_fetches.store(true, Ordering::SeqCst);
    app.execute("remote.revert", Vec::new()).unwrap();
    wait_until(&mut app, "the revert did not start", |_| {
        host.fetch_started.load(Ordering::SeqCst)
    });
    app.execute(
        "project.replace",
        vec!["needle".into(), "--with".into(), "pin".into()],
    )
    .unwrap();
    let rel = robotou_core::workspace_fs::RelPath::parse("README.md").unwrap();
    wait_until(&mut app, "the preview did not start to read", |app| {
        app.remote.workspace.as_ref().unwrap().file_ops.held(&rel)
    });
    host.hold_fetches.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the replace preview did not arrive", |app| {
        message(app).contains("replacement preview:")
    });
    settle_files(&mut app);
    let screen = screen_text(&mut app);
    assert!(
        screen.contains("may be the same host file as alias.md"),
        "{screen}"
    );
}

#[test]
fn a_stale_clean_copy_follows_a_successful_host_replace() {
    let (host, mut app) = test_workspace("replace-stale-copy");
    std::fs::write(host.root.join("README.md"), "needle old\n").unwrap();
    let copy = app.files_root().join("README.md");
    open_copy(&mut app, &copy);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    std::fs::write(host.root.join("README.md"), "needle fresh\n").unwrap();

    remote_replace_preview(&mut app, "needle", "pin");
    remote_replace_apply(&mut app);

    assert_eq!(host_text(&host, "README.md"), "pin fresh\n");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "pin fresh\n");
    assert_eq!(
        state_of(&app, "README.md"),
        Some(crate::remote_files::CopyState::OnHost)
    );
    host.offline.store(true, Ordering::SeqCst);
    app.open_file(copy.clone());
    assert_eq!(editor_text(&mut app, &copy), "pin fresh\n");
}

#[test]
fn a_save_while_a_host_replace_runs_is_sent_after_it_without_losing_text() {
    let (host, mut app) = test_workspace("replace-save-race");
    std::fs::write(host.root.join("README.md"), "needle\n").unwrap();
    let copy = app.files_root().join("README.md");
    open_copy(&mut app, &copy);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    remote_replace_preview(&mut app, "needle", "pin");

    host.store_started.store(false, Ordering::SeqCst);
    host.hold_saves.store(true, Ordering::SeqCst);
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    wait_until(&mut app, "the replace write did not start", |_| {
        host.store_started.load(Ordering::SeqCst)
    });
    let root = app.files_root();
    let (ok, answer) = app.edit_tool(
        &root,
        &serde_json::json!({
            "path": "README.md",
            "old_text": "needle",
            "new_text": "saved while replacing"
        }),
    );
    assert!(ok, "{answer}");
    app.remote_file_saved(&copy);
    let saved = std::fs::read_to_string(&copy).unwrap();

    host.hold_saves.store(false, Ordering::SeqCst);
    wait_remote_replace_apply(&mut app);
    settle_files(&mut app);

    assert_eq!(host_text(&host, "README.md"), saved);
    assert!(saved.contains("saved while replacing"));
    assert_eq!(
        state_of(&app, "README.md"),
        Some(crate::remote_files::CopyState::OnHost)
    );
}

#[test]
fn files_held_by_a_move_or_open_as_sql_are_left_out() {
    let (host, mut app) = test_workspace("replace-held");
    std::fs::write(host.root.join("README.md"), "needle move\n").unwrap();
    std::fs::write(host.root.join("database.txt"), "needle sql\n").unwrap();
    let moved = app.files_root().join("README.md");
    host.hold_moves.store(true, Ordering::SeqCst);
    start_rename(&mut app, "README.md", "moved.md");
    wait_until(&mut app, "the move did not hold its file", |app| {
        app.remote_path_held(&moved)
    });
    let database = app.files_root().join("database.txt");
    app.remote
        .workspace
        .as_mut()
        .unwrap()
        .file_ops
        .record_database(database);

    remote_replace_preview(&mut app, "needle", "pin");
    let shown = screen_text(&mut app);
    assert!(shown.contains("another host file operation"), "{shown}");
    assert!(shown.contains("DB box"), "{shown}");

    host.hold_moves.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the move did not finish", |app| move_idle(app));
}

#[test]
fn a_lost_host_write_answer_is_not_retried_and_its_copy_is_not_trusted() {
    let (host, mut app) = test_workspace("replace-lost-answer");
    std::fs::write(host.root.join("README.md"), "needle\n").unwrap();
    let copy = app.files_root().join("README.md");
    open_copy(&mut app, &copy);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    remote_replace_preview(&mut app, "needle", "pin");
    let before = host.stores.load(Ordering::SeqCst);
    host.lose_store_reply.store(true, Ordering::SeqCst);

    remote_replace_apply(&mut app);
    for _ in 0..5 {
        app.tick();
    }

    assert_eq!(host_text(&host, "README.md"), "pin\n");
    assert_eq!(host.stores.load(Ordering::SeqCst), before + 1);
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "needle\n");
    assert!(matches!(
        state_of(&app, "README.md"),
        Some(crate::remote_files::CopyState::Conflict { .. })
    ));
    assert!(replace_status(&app).contains("1 unconfirmed"));
}

#[test]
fn closing_a_remote_workspace_is_refused_while_replacements_are_applied() {
    let (host, mut app) = test_workspace("replace-close");
    std::fs::write(host.root.join("README.md"), "needle\n").unwrap();
    remote_replace_preview(&mut app, "needle", "pin");
    host.store_started.store(false, Ordering::SeqCst);
    host.hold_saves.store(true, Ordering::SeqCst);
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    wait_until(&mut app, "the replace write did not start", |_| {
        host.store_started.load(Ordering::SeqCst)
    });

    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_some());
    assert!(message(&app).contains("replacements are still being applied"));

    host.hold_saves.store(false, Ordering::SeqCst);
    wait_remote_replace_apply(&mut app);
}

#[test]
fn a_refused_open_does_not_retarget_an_opening_already_in_progress() {
    let (host, mut app) = test_workspace("parent-refused-opening");
    std::fs::create_dir(host.root.join("p")).unwrap();
    std::fs::write(host.root.join("README.md"), "needle\n").unwrap();
    app.remote.open_files = open_host_files_at_any_root;
    host.list_started.store(false, Ordering::SeqCst);
    host.hold_lists.store(true, Ordering::SeqCst);
    assert!(app.remote_open_at("dev", Some("/home/deb/other".into())));
    wait_until(&mut app, "the other root listing did not start", |_| {
        host.list_started.load(Ordering::SeqCst)
    });

    remote_replace_preview(&mut app, "needle", "pin");
    host.store_started.store(false, Ordering::SeqCst);
    host.hold_saves.store(true, Ordering::SeqCst);
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    wait_until(&mut app, "the replace write did not start", |_| {
        host.store_started.load(Ordering::SeqCst)
    });

    assert!(!app.remote_open_at("dev", Some("/home/deb".into())));
    assert!(message(&app).contains("replacements are still being applied"));

    host.hold_saves.store(false, Ordering::SeqCst);
    wait_remote_replace_apply(&mut app);
    host.hold_lists.store(false, Ordering::SeqCst);
    settle(&mut app);
    settle_files(&mut app);

    assert_eq!(
        app.remote
            .workspace
            .as_ref()
            .map(|workspace| workspace.root.as_str()),
        Some("/home/deb/other")
    );
    assert_eq!(app.panes[&app.docks.files].save_state()["selected"], "");
}

#[test]
fn replace_on_a_host_without_search_says_what_project_find_says() {
    let (host, mut app) = test_workspace("replace-no-search");
    host.can_search.store(false, Ordering::SeqCst);
    app.execute(
        "project.replace",
        vec!["needle".into(), "--with".into(), "pin".into()],
    )
    .unwrap();
    wait_until(&mut app, "the missing server was not reported", |app| {
        message(app).contains("no connection to the host's robotou server")
    });
    assert!(!app
        .panes
        .values()
        .any(|pane| pane.kind() == robotou_core::PaneKind::Replace));
}

#[test]
fn a_local_preview_cannot_apply_after_a_host_workspace_opens() {
    let local = scratch("local-replace-switch");
    let file = local.join("a.txt");
    std::fs::write(&file, "needle\n").unwrap();
    let mut app = App::new_with_root(&local);
    let (_server, link) = crate::agent_remote::server_for_tests();
    app.local_link = Some(link);
    app.execute(
        "project.replace",
        vec!["needle".into(), "--with".into(), "pin".into()],
    )
    .unwrap();
    wait_until(&mut app, "replace preview never arrived", |app| {
        app.panes
            .values()
            .any(|pane| pane.kind() == robotou_core::PaneKind::Replace)
    });

    new_host("replace-switch");
    let (configured, transport) = app_with(probe_ok());
    app.remote.transport = transport;
    app.remote.hosts = configured.remote.hosts;
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("cache-replace-switch"));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    assert!(app.remote.workspace.is_some());

    app.execute("project.replace_apply", vec!["0:0".into()])
        .unwrap();
    assert_eq!(std::fs::read_to_string(file).unwrap(), "needle\n");
    assert!(!app.replace_is_applying());
}

#[test]
fn saving_a_remote_file_writes_it_on_the_host() {
    let host = new_host("save");
    let mut app = remote_workspace_app(&scratch("local-b"), &scratch("cache-b"));
    let copy = edit_and_save(&mut app, "// edited\n");
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "// edited\nfn main() {}\n"
    );
    assert_eq!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::OnHost)
    );
    assert!(status_line(&mut app).contains("saved to the host: src/main.rs"));
    assert_eq!(host.fetches.lock().unwrap().len(), 1);

    // A second save is checked against the version the first one wrote, so it goes through.
    app.execute("editor.insert_text", vec!["// again\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    assert!(std::fs::read_to_string(host.root.join("src/main.rs"))
        .unwrap()
        .starts_with("// edited\n// again\n"));
    // Opening it again switches to the open copy rather than fetching over it.
    app.open_file(copy);
    assert_eq!(host.fetches.lock().unwrap().len(), 1);
    // A session does not reopen the copy as a local file.
    let session = serde_json::to_string(&app.capture()).unwrap();
    assert!(!session.contains("main.rs"), "{session}");
}

#[cfg(unix)]
#[test]
fn an_agent_copy_using_a_resolved_cache_path_blocks_close() {
    let host = new_host("canonical-cache-close");
    let cache = linked_cache("canonical-cache-close");
    let mut app = remote_workspace_app(&scratch("canonical-cache-close-local"), &cache);
    let (ok, text) = agent_call(
        &mut app,
        "write_file",
        serde_json::json!({"path":"src/main.rs","content":"agent text\n"}),
    );
    assert!(ok, "{text}");
    settle_files(&mut app);
    assert_eq!(host_text(&host, "src/main.rs"), "agent text\n");
    let paths: Vec<_> = app
        .panes
        .values()
        .flat_map(|pane| pane.open_file_paths())
        .collect();
    assert!(!paths.is_empty());

    app.execute("remote.close", Vec::new()).unwrap();

    if app.remote.workspace.is_none() {
        app.open_file(paths[0].clone());
        insert_and_save(&mut app, "SAVED AFTER THE UNREFUSED CLOSE\n");
        let saved = std::fs::read(&paths[0]).unwrap();
        app.execute("editor.close_tab", Vec::new()).unwrap();
        app.execute("remote.open", vec!["dev".into()]).unwrap();
        settle(&mut app);
        open_main(&mut app);
        assert_eq!(
            std::fs::read(&paths[0]).unwrap(),
            saved,
            "a live remote buffer escaped the close guard, and its saved text was overwritten"
        );
        panic!("a live remote buffer escaped the close guard: {paths:?}");
    }
}

#[test]
fn full_windows_names_are_compared_as_a_uri_gives_them() {
    use crate::remote_files::without_verbatim;
    let plain = |path: &str| without_verbatim(PathBuf::from(path));
    assert_eq!(plain(r"\\?\C:\a b"), PathBuf::from(r"C:\a b"));
    assert_eq!(
        plain(r"\\?\UNC\server\share\a"),
        PathBuf::from(r"\\server\share\a")
    );
    assert_eq!(plain(r"\\server\share"), PathBuf::from(r"\\server\share"));
    assert_eq!(plain("/home/me"), PathBuf::from("/home/me"));
}

#[test]
fn a_copy_opened_by_the_canonical_cache_path_saves_as_one_buffer() {
    let host = new_host("canonical-cache-save");
    let cache = cache_with_another_resolved_name("canonical-cache-save");
    let mut app = remote_workspace_app(&scratch("canonical-cache-save-local"), &cache);
    let own = app.files_root().join("src/main.rs");
    let resolved = resolved_copy(&app, "src/main.rs");
    assert_ne!(own, resolved, "the test needs the cache's other name");
    // As a language server gives it: on Windows without the verbatim prefix.
    let from_uri = crate::workspaces::strip_verbatim(resolved.clone());
    assert_eq!(app.remote_copy_path(&from_uri), Some(own.clone()));

    open_copy(&mut app, &resolved);
    insert_and_save(&mut app, "// canonical save\n");
    settle_files(&mut app);

    assert!(host_text(&host, "src/main.rs").starts_with("// canonical save\n"));
    let open: Vec<PathBuf> = app
        .panes
        .values()
        .flat_map(|pane| pane.open_file_paths())
        .filter(|path| path.ends_with("src/main.rs"))
        .collect();
    assert_eq!(open, [own]);
    assert_eq!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::OnHost)
    );
}

#[cfg(unix)]
#[test]
fn a_copy_opened_by_the_resolved_cache_path_follows_a_move() {
    let host = new_host("canonical-cache-move");
    let cache = linked_cache("canonical-cache-move");
    let mut app = remote_workspace_app(&scratch("canonical-cache-move-local"), &cache);
    let old = resolved_copy(&app, "src/main.rs");
    let new = app.files_root().join("src/app.rs");
    open_copy(&mut app, &old);

    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Move {
        from: old,
        to: resolved_copy(&app, "src/app.rs"),
    });
    wait_until(&mut app, "the resolved copy did not move", |app| {
        files_idle(app) && host.root.join("src/app.rs").is_file()
    });

    assert!(is_open(&app, &new));
    assert_eq!(
        app.panes
            .values()
            .flat_map(|pane| pane.open_file_paths())
            .filter(|path| path.ends_with("src/app.rs"))
            .count(),
        1
    );
    insert_and_save(&mut app, "// after resolved move\n");
    settle_files(&mut app);
    assert!(host_text(&host, "src/app.rs").starts_with("// after resolved move\n"));
}

#[cfg(unix)]
#[test]
fn deleting_a_copy_by_the_resolved_cache_path_closes_the_same_buffer() {
    let host = new_host("canonical-cache-delete");
    let cache = linked_cache("canonical-cache-delete");
    let mut app = remote_workspace_app(&scratch("canonical-cache-delete-local"), &cache);
    let own = app.files_root().join("src/main.rs");
    let resolved = resolved_copy(&app, "src/main.rs");
    open_copy(&mut app, &resolved);

    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Delete(resolved));
    wait_until(&mut app, "the resolved copy was not deleted", |app| {
        files_idle(app) && !host.root.join("src/main.rs").exists()
    });

    assert!(!own.exists());
    assert!(!is_open(&app, &own));
    assert!(state_of(&app, "src/main.rs").is_none());
}

#[cfg(unix)]
#[test]
fn a_resolved_copy_blocks_switching_workspaces() {
    new_host("canonical-cache-switch");
    let cache = linked_cache("canonical-cache-switch");
    let mut app = remote_workspace_app(&scratch("canonical-cache-switch-local"), &cache);
    let copy = resolved_copy(&app, "src/main.rs");
    open_copy(&mut app, &copy);
    let other = scratch("canonical-cache-switch-other");

    app.execute("workspace.open", vec![other.to_string_lossy().into_owned()])
        .unwrap();

    assert!(!app.quit && app.switch_to.is_none());
    assert!(app.remote.workspace.is_some());
}

/// `src/main.rs` open as a local file by the cache's other name, its workspace closed.
fn open_before_its_workspace(tag: &str) -> (Arc<DirFiles>, App, PathBuf, PathBuf) {
    let host = new_host(tag);
    let cache = cache_with_another_resolved_name(tag);
    let mut app = remote_workspace_app(&scratch(&format!("{tag}-local")), &cache);
    let own = open_main(&mut app);
    settle_files(&mut app);
    let other = resolved_copy(&app, "src/main.rs");
    assert_ne!(own, other);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    app.open_file(other.clone());
    (host, app, own, other)
}

fn open_paths(app: &App) -> Vec<PathBuf> {
    app.panes
        .values()
        .flat_map(|pane| pane.open_file_paths())
        .collect()
}

#[test]
fn an_injected_session_marker_failure_leaves_open_aliases_untouched() {
    const CHILD: &str = "ROBOTOU_MARKER_FAILURE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("remote_tests::an_injected_session_marker_failure_leaves_open_aliases_untouched")
            .args(["--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, home.path())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "isolated marker regression ended {status}"
        );
        return;
    }

    let (_host, mut app, _own, other) = open_before_its_workspace("marker-failure-before-takeover");
    app.session_name = crate::workspaces::session_for_folder(&app.files_root());
    let session_name = app.session_name.clone();
    let (_, lock) = crate::workspaces::SessionLock::acquire_resolved(&session_name).unwrap();
    app.persist = true;
    app.session_lock = Some(lock);
    app.save_now().unwrap();
    app.remote.fail_session_marker = true;

    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);

    assert!(app.remote.workspace.is_none());
    assert_eq!(app.session_name, session_name);
    assert!(is_open(&app, &other));
    assert_eq!(open_paths(&app), [other]);
    assert!(message(&app).contains("injected last-session failure"));
}

#[test]
fn a_file_open_before_its_workspace_opens_again_by_its_own_name() {
    let (host, mut app, own, _) = open_before_its_workspace("open-before");
    app.execute("debug.toggle_breakpoint", Vec::new()).unwrap();
    std::fs::write(host.root.join("src/main.rs"), "NEW HOST TEXT\n").unwrap();

    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    wait_until(&mut app, "the file did not open again", |app| {
        files_idle(app) && is_open(app, &own)
    });

    assert_eq!(open_paths(&app), std::slice::from_ref(&own));
    assert_eq!(app.current_text(&own).unwrap(), "NEW HOST TEXT\n");
    assert_eq!(app.debug.breakpoints.keys().collect::<Vec<_>>(), [&own]);
    insert_and_save(&mut app, "// saved\n");
    settle_files(&mut app);
    assert_eq!(host_text(&host, "src/main.rs"), "// saved\nNEW HOST TEXT\n");
}

#[test]
fn text_saved_before_its_workspace_opens_is_kept_and_not_sent_over_a_newer_one() {
    let (host, mut app, own, _) = open_before_its_workspace("saved-before");
    insert_and_save(&mut app, "SAVED HERE\n");
    std::fs::write(host.root.join("src/main.rs"), "NEW HOST TEXT\n").unwrap();

    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    settle_files(&mut app);

    assert_eq!(open_paths(&app), std::slice::from_ref(&own));
    assert!(app.current_text(&own).unwrap().starts_with("SAVED HERE\n"));
    // Sent at once or now, it finds the newer text.
    app.execute("remote.push", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(host_text(&host, "src/main.rs"), "NEW HOST TEXT\n");
    assert!(matches!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::Conflict { .. })
    ));
}

#[test]
fn a_file_open_before_its_workspace_whose_copy_is_gone_is_asked_about() {
    let (host, mut app, _, other) = open_before_its_workspace("gone-before");
    std::fs::write(host.root.join("src/main.rs"), "NEW HOST TEXT\n").unwrap();
    std::fs::remove_file(&other).unwrap();

    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);

    assert!(app.remote.workspace.is_none());
    assert!(message(&app).contains("save or close src/main.rs first"));
    assert_eq!(open_paths(&app), [other]);
    assert_eq!(host_text(&host, "src/main.rs"), "NEW HOST TEXT\n");
}

#[test]
fn a_paused_line_stays_visible_when_its_file_opens_again() {
    let (_, mut app, own, other) = open_before_its_workspace("paused-line");
    app.execute("debug.toggle_breakpoint", Vec::new()).unwrap();
    app.debug.spawn = |_, _, _| Ok(robotou_dap::testing::fake_adapter_mapped(None).0);
    app.execute("debug.start", vec![other.to_string_lossy().into_owned()])
        .unwrap();
    wait_until(&mut app, "debugger did not pause", |app| {
        app.debug
            .session
            .as_ref()
            .unwrap()
            .current_location()
            .is_some_and(|(_, line)| line == 1)
    });
    let before = screen_text_sized(&mut app, 160, 48);
    assert!(
        before
            .lines()
            .any(|line| line.contains('▶') && line.contains("fn main")),
        "before takeover:\n{before}"
    );
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    wait_until(&mut app, "file did not reopen", |app| {
        files_idle(app) && is_open(app, &own)
    });
    // Select the same frame again, so this is not merely an old display awaiting a refresh.
    app.execute("debug.frame", vec!["0".into()]).unwrap();
    assert!(app
        .debug
        .session
        .as_ref()
        .unwrap()
        .current_location()
        .is_some());
    let screen = screen_text_sized(&mut app, 160, 48);
    assert!(
        screen
            .lines()
            .any(|line| line.contains('▶') && line.contains("fn main")),
        "opening the workspace hid the paused line:\n{screen}"
    );
}

#[test]
fn a_late_edit_for_a_file_open_before_its_workspace_is_not_applied() {
    let (host, mut app, own, other) = open_before_its_workspace("late-code-action");
    let mut opts = robotou_lsp::testing::FakeOpts::default();
    let uri = url::Url::from_file_path(&other).unwrap().to_string();
    opts.canned.insert("applyEdit".into(), serde_json::json!({"edit": {"documentChanges": [{
        "textDocument": {"uri": uri, "version": 0},
        "edits": [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}},
                   "newText": "fn main() { /* local code action */ }\n"}]
    }]}}));
    let (log, _) = std::sync::mpsc::channel();
    let mut fake = robotou_lsp::testing::fake_spawner(opts, log, Arc::new(AtomicUsize::new(0)));
    let waiting = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let (wait_thread, release_thread) = (waiting.clone(), release.clone());
    let spawner: robotou_lsp::Spawner = Box::new(move |id, argv, cwd, events| {
        let (intercept, incoming) = std::sync::mpsc::channel();
        let client = fake(id, argv, cwd, intercept)?;
        let (waiting, release) = (wait_thread.clone(), release_thread.clone());
        std::thread::spawn(move || {
            for event in incoming {
                if matches!(&event.1, robotou_lsp::client::Incoming::Request { method, .. } if method == "workspace/applyEdit")
                {
                    waiting.store(true, Ordering::SeqCst);
                    let start = Instant::now();
                    while !release.load(Ordering::SeqCst)
                        && start.elapsed() < Duration::from_secs(10)
                    {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                if events.send(event).is_err() {
                    break;
                }
            }
        });
        Ok(client)
    });
    app.lsp = robotou_lsp::LspManager::with_spawner(
        robotou_lsp::LspConfig::defaults(),
        other.parent().unwrap().to_path_buf(),
        spawner,
    );
    app.lsp.sync(robotou_core::DocSync::Open {
        path: other.clone(),
        version: 0,
        text: "fn main() {}\n".into(),
        language: "rust".into(),
    });
    wait_until(&mut app, "local server did not start", |app| {
        app.lsp
            .status()
            .iter()
            .any(|s| s.state == robotou_lsp::ServerState::Running)
    });
    app.request_lsp(robotou_core::LspCall {
        path: other,
        version: 0,
        kind: robotou_core::LspCallKind::ExecuteCommand {
            command: "fix".into(),
            arguments: Vec::new(),
        },
    });
    wait_until(&mut app, "local code action did not start", |_| {
        waiting.load(Ordering::SeqCst)
    });
    std::fs::write(host.root.join("src/main.rs"), "fn host_version() {}\n").unwrap();
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    settle_files(&mut app);
    release.store(true, Ordering::SeqCst);
    wait_until(&mut app, "code action was not handled", |app| {
        message(app).contains("not applied")
    });
    app.open_file(own.clone());
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(
        host_text(&host, "src/main.rs"),
        "fn host_version() {}\n",
        "an edit for the closed local document replaced the newly fetched host version"
    );
}

#[test]
fn unsaved_text_in_a_file_open_before_its_workspace_is_asked_about() {
    let (_, mut app, own, other) = open_before_its_workspace("unsaved-before");
    app.execute("editor.insert_text", vec!["UNSAVED\n".into()])
        .unwrap();

    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);

    assert!(app.remote.workspace.is_none());
    assert!(message(&app).contains("save or close src/main.rs first"));
    assert_eq!(open_paths(&app), std::slice::from_ref(&other));
    assert!(app.current_text(&other).unwrap().starts_with("UNSAVED\n"));

    app.execute("editor.save", Vec::new()).unwrap();
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    settle_files(&mut app);
    assert_eq!(open_paths(&app), std::slice::from_ref(&own));
    assert!(app.current_text(&own).unwrap().starts_with("UNSAVED\n"));
}

#[cfg(unix)]
#[test]
fn a_resolved_copy_blocks_loading_a_session() {
    new_host("canonical-cache-session");
    let cache = linked_cache("canonical-cache-session");
    let mut app = remote_workspace_app(&scratch("canonical-cache-session-local"), &cache);
    let copy = resolved_copy(&app, "src/main.rs");
    open_copy(&mut app, &copy);
    let mut session = App::new_with_root(&scratch("canonical-cache-session-other")).capture();
    session.tabs[0].name = "must not load over a copy".into();

    app.apply_session(session);

    assert!(app.remote.workspace.is_some());
    assert_ne!(app.ws.tabs[0].name, "must not load over a copy");
}

#[cfg(unix)]
#[test]
fn local_delete_does_not_retarget_a_path_with_parent_components() {
    let root = scratch("local-delete-parent-components");
    let elsewhere = scratch("local-delete-parent-components-elsewhere");
    std::fs::create_dir(elsewhere.join("dir")).unwrap();
    std::os::unix::fs::symlink(elsewhere.join("dir"), root.join("link")).unwrap();
    std::fs::write(root.join("notes.txt"), "KEEP THIS LOCAL FILE\n").unwrap();
    std::fs::write(elsewhere.join("notes.txt"), "the named file\n").unwrap();
    let mut app = App::new_with_root(&root);
    let typed = root.join("link/../notes.txt");
    assert_eq!(std::fs::read_to_string(&typed).unwrap(), "the named file\n");

    app.execute(
        "files.delete_now",
        vec![typed.to_string_lossy().into_owned()],
    )
    .unwrap();
    wait_until(&mut app, "delete neither finished nor refused", |app| {
        !root.join("notes.txt").exists()
            || app
                .status
                .as_ref()
                .is_some_and(|(message, _)| message == "select a file or a folder")
    });

    assert!(
        root.join("notes.txt").exists(),
        "deleted another file, not the named path"
    );
}

#[test]
fn deleting_on_the_host_takes_the_copy_along_but_never_changes_it_does_not_have() {
    let host = new_host("delete");
    let mut app = remote_workspace_app(&scratch("local-del"), &scratch("cache-del"));
    let copy = app.files_root().join("src").join("main.rs");
    let folder = app.files_root().join("src").display().to_string();
    let on_host = host.root.join("src/main.rs");
    let delete = |app: &mut App| {
        app.execute("files.delete_now", vec![folder.clone()])
            .unwrap();
        let start = Instant::now();
        loop {
            app.tick();
            let said = status_line(app);
            if said.contains("not deleted") || said.contains("deleted src") {
                return said;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "{said}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    app.open_file(copy.clone());
    editor_text(&mut app, &copy);

    // Unsaved here.
    app.execute("editor.insert_text", vec!["// mine\n".into()])
        .unwrap();
    let said = delete(&mut app);
    assert!(said.contains("unsaved changes in main.rs"), "{said}");

    // Saved here, and the host has something else.
    std::fs::write(&on_host, "fn theirs() {}\n").unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    let said = delete(&mut app);
    assert!(said.contains("your changes to src/main.rs"), "{said}");
    assert!(on_host.exists() && copy.exists());

    app.execute("remote.revert", Vec::new()).unwrap();
    settle_files(&mut app);
    editor_text(&mut app, &copy);
    let said = delete(&mut app);
    assert!(said.contains("deleted src"), "{said}");
    assert!(!host.root.join("src").exists() && !copy.exists());
    assert!(state_of(&app, "src/main.rs").is_none());
    assert!(app
        .panes
        .values()
        .all(|p| p.open_file_text(&copy).is_none()));
}

fn start_marked_delete_with_first_entry_held(app: &mut App, host: &DirFiles) {
    host.hold_removes.store(true, Ordering::SeqCst);
    app.execute("panel.toggle_files", Vec::new()).unwrap();
    wait_until(app, "the files tree did not appear", |app| {
        crate::tests::screen(app).contains("z.txt")
    });
    press(app, KeyCode::Home);
    press(app, KeyCode::Down);
    for _ in 0..3 {
        press(app, KeyCode::Char(' '));
    }
    press(app, KeyCode::Delete);
    std::thread::sleep(Duration::from_millis(650));
    press(app, KeyCode::Delete);
    wait_until(app, "the first marked delete did not start", |_| {
        host.remove_started.load(Ordering::SeqCst)
    });
}

fn make_second_delete_unsaved(app: &mut App) -> PathBuf {
    let readme = app.files_root().join("README.md");
    app.open_file(readme.clone());
    editor_text(app, &readme);
    app.execute("editor.insert_text", vec!["UNSAVED\n".into()])
        .unwrap();
    readme
}

#[test]
fn every_marked_local_delete_rechecks_unsaved_text_and_continues() {
    let files = new_host("marked-local-fresh-check");
    std::fs::write(files.root.join("z.txt"), "later\n").unwrap();
    let mut app = App::new_with_root(&files.root);
    let mut pane = robotou_files::FilesPane::with_backend(&files.root, files.clone());
    assert!(pane.wait_idle(Duration::from_secs(10)));
    app.panes.insert(app.docks.files, Box::new(pane));

    start_marked_delete_with_first_entry_held(&mut app, &files);
    let readme = make_second_delete_unsaved(&mut app);
    files.hold_removes.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the local marked delete did not finish", |app| {
        status_line(app).contains("2 done, 1 not done")
    });

    assert!(!files.root.join("src").exists());
    assert!(readme.exists());
    assert!(!files.root.join("z.txt").exists());
    assert!(app.current_text(&readme).unwrap().starts_with("UNSAVED\n"));
    assert!(crate::tests::screen(&mut app).contains("1 marked"));
    let said = status_line(&mut app);
    assert!(said.contains("unsaved changes in README.md"), "{said}");
}

#[test]
fn every_marked_host_delete_rechecks_unsaved_text_and_continues() {
    let host = new_host("marked-host-fresh-check");
    std::fs::write(host.root.join("z.txt"), "later\n").unwrap();
    let mut app = remote_workspace_app(
        &scratch("marked-host-fresh-check-local"),
        &scratch("marked-host-fresh-check-cache"),
    );

    start_marked_delete_with_first_entry_held(&mut app, &host);
    let readme = make_second_delete_unsaved(&mut app);
    host.hold_removes.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the host marked delete did not finish", |app| {
        files_idle(app) && status_line(app).contains("2 done, 1 not done")
    });

    assert!(!host.root.join("src").exists());
    assert!(host.root.join("README.md").exists());
    assert!(!host.root.join("z.txt").exists());
    assert!(app.current_text(&readme).unwrap().starts_with("UNSAVED\n"));
    assert!(crate::tests::screen(&mut app).contains("1 marked"));
    let said = status_line(&mut app);
    assert!(said.contains("unsaved changes in README.md"), "{said}");
}

#[test]
fn a_marked_host_delete_stops_after_the_running_entry() {
    let (host, mut app) = test_workspace("marked-delete-stop");
    host.hold_removes.store(true, Ordering::SeqCst);
    wait_until(&mut app, "the host tree did not appear", |app| {
        crate::tests::screen(app).contains("README.md")
    });
    app.execute("panel.toggle_files", Vec::new()).unwrap();
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Delete);
    std::thread::sleep(Duration::from_millis(650));
    press(&mut app, KeyCode::Delete);
    wait_until(&mut app, "the marked delete did not start", |_| {
        host.remove_started.load(Ordering::SeqCst)
    });
    press(&mut app, KeyCode::Esc);
    host.hold_removes.store(false, Ordering::SeqCst);
    wait_until(
        &mut app,
        "the running marked delete did not finish",
        |app| files_idle(app) && !host.root.join("src").exists(),
    );
    assert!(
        host.root.join("README.md").exists(),
        "the unstarted entry stayed"
    );
    assert!(status_line(&mut app).contains("1 done, 1 not done"));
}

#[test]
fn a_lost_connection_stops_the_rest_of_a_marked_host_delete() {
    let (host, mut app) = test_workspace("marked-delete-lost");
    host.lose_removes.store(true, Ordering::SeqCst);
    wait_until(&mut app, "the host tree did not appear", |app| {
        crate::tests::screen(app).contains("README.md")
    });
    app.execute("panel.toggle_files", Vec::new()).unwrap();
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Delete);
    std::thread::sleep(Duration::from_millis(650));
    press(&mut app, KeyCode::Delete);
    wait_until(&mut app, "the marked delete did not stop", |app| {
        status_line(app).contains("0 done, 2 not done")
    });
    assert!(host.root.join("src").exists());
    assert!(host.root.join("README.md").exists());
    assert!(crate::tests::screen(&mut app).contains("2 marked"));
}

#[test]
fn an_unrelated_rename_does_not_finish_a_queued_delete() {
    let host = new_host("marked-delete-unrelated-rename");
    std::fs::write(host.root.join("z.txt"), "unrelated\n").unwrap();
    let mut app = remote_workspace_app(
        &scratch("marked-delete-unrelated-rename-local"),
        &scratch("marked-delete-unrelated-rename-cache"),
    );
    host.hold_removes.store(true, Ordering::SeqCst);
    app.execute("panel.toggle_files", Vec::new()).unwrap();
    wait_until(&mut app, "the host tree did not refresh", |app| {
        crate::tests::screen(app).contains("z.txt")
    });
    press(&mut app, KeyCode::Home);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Delete);
    std::thread::sleep(Duration::from_millis(650));
    press(&mut app, KeyCode::Delete);
    wait_until(&mut app, "the queued delete did not start", |_| {
        host.remove_started.load(Ordering::SeqCst)
    });

    app.execute(
        "files.rename",
        vec!["z.txt".into(), "--to".into(), "renamed.txt".into()],
    )
    .unwrap();
    wait_until(&mut app, "the unrelated rename did not finish", |_| {
        host.root.join("renamed.txt").is_file()
    });
    assert_eq!(
        app.remote
            .workspace
            .as_ref()
            .unwrap()
            .file_ops
            .deletes()
            .count(),
        1,
        "the second queued delete must not start"
    );

    host.hold_removes.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the queued delete did not finish", |app| {
        files_idle(app)
    });
}

#[test]
fn batch_cut_on_host_reviews_real_paths_and_stops_after_the_running_entry() {
    let host = new_host("cut-on-host");
    std::fs::write(host.root.join("z.txt"), "second\n").unwrap();
    let cache = scratch("cut-on-host-cache");
    let mut app = remote_workspace_app(&scratch("cut-on-host-local"), &cache);
    app.execute("panel.toggle_files", Vec::new()).unwrap();
    wait_until(&mut app, "the host tree did not refresh", |app| {
        crate::tests::screen(app).contains("z.txt")
    });
    for code in [
        KeyCode::End,
        KeyCode::Up,
        KeyCode::Char(' '),
        KeyCode::Char(' '),
    ] {
        press(&mut app, code);
    }
    app.execute("files.cut", vec![]).unwrap();
    press(&mut app, KeyCode::Backspace);
    press(&mut app, KeyCode::Down);
    app.execute("files.paste", vec![]).unwrap();
    let review = crate::confirm::asked(&app);
    for name in ["src", "README.md", "z.txt"] {
        assert!(
            review.contains(&format!("deb@dev:/home/deb/p/{name}")),
            "{review}"
        );
    }
    assert!(!review.contains(cache.to_str().unwrap()));
    let original = std::mem::replace(
        &mut app.remote.workspace.as_mut().unwrap().destination,
        "other-host".into(),
    );
    app.answer_confirm(true);
    assert!(!app.can_paste_files());
    app.remote.workspace.as_mut().unwrap().destination = original;
    app.execute("files.paste", vec![]).unwrap();
    host.hold_moves.store(true, Ordering::SeqCst);
    app.answer_confirm(true);
    press(&mut app, KeyCode::Esc);
    host.hold_moves.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the pasted move queue did not stop", |app| {
        files_idle(app) && status_line(app).contains("1 done, 1 not done")
    });
    assert!(host.root.join("src/README.md").is_file());
    assert!(host.root.join("z.txt").is_file());
    assert!(!host.root.join("src/z.txt").exists());
    assert_eq!(
        app.panes[&app.docks.files].file_selection(),
        [app.files_root().join("z.txt")]
    );
}

#[test]
fn a_lost_move_reply_stops_unstarted_marked_moves() {
    let host = new_host("marked-move-lost-reply");
    std::fs::write(host.root.join("z.txt"), "second\n").unwrap();
    let mut app = remote_workspace_app(
        &scratch("marked-move-lost-reply-local"),
        &scratch("marked-move-lost-reply-cache"),
    );
    host.lose_move_reply.store(true, Ordering::SeqCst);
    app.execute("panel.toggle_files", Vec::new()).unwrap();
    wait_until(&mut app, "the host tree did not refresh", |app| {
        crate::tests::screen(app).contains("z.txt")
    });
    press(&mut app, KeyCode::Home);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char(' '));
    app.execute("files.move_prompt", Vec::new()).unwrap();
    app.execute("files.move_marked", vec!["src".into()])
        .unwrap();

    wait_until(&mut app, "the uncertain move queue did not finish", |app| {
        files_idle(app) && status_line(app).contains("1 done, 1 not done")
    });
    assert!(host.root.join("src/README.md").is_file());
    assert!(host.root.join("z.txt").is_file());
    assert!(!host.root.join("src/z.txt").exists());
}

#[cfg(unix)]
#[test]
fn awkward_marked_names_are_the_only_fake_host_delete_move_and_download_targets() {
    let host = new_host("awkward-marked-host");
    make_awkward_host_files(&host.root);
    std::fs::create_dir(host.root.join("moved")).unwrap();
    let mut app = remote_workspace_app(
        &scratch("awkward-marked-host-local"),
        &scratch("awkward-marked-host-cache"),
    );
    let download = scratch("awkward-marked-host-download");
    app.execute("panel.toggle_files", Vec::new()).unwrap();
    wait_until(&mut app, "the initial host tree did not appear", |app| {
        crate::tests::screen(app).contains("README.md")
    });

    mark_awkward_host_files(&mut app, &host);
    press(&mut app, KeyCode::Delete);
    std::thread::sleep(Duration::from_millis(650));
    press(&mut app, KeyCode::Delete);
    wait_until(&mut app, "the awkward host delete did not finish", |app| {
        files_idle(app) && status_line(app).contains("9 done, 0 not done")
    });
    for (marked, unmarked) in awkward_names() {
        assert!(!host.root.join(marked).exists(), "{marked}");
        assert!(host.root.join(unmarked).is_file(), "{unmarked}");
    }

    make_awkward_host_files(&host.root);
    mark_awkward_host_files(&mut app, &host);
    app.execute("files.move_prompt", Vec::new()).unwrap();
    app.execute("files.move_marked", vec!["moved".into()])
        .unwrap();
    app.mode = Mode::Normal;
    wait_until(&mut app, "the awkward host move did not finish", |app| {
        files_idle(app) && status_line(app).contains("9 done, 0 not done")
    });
    for (marked, unmarked) in awkward_names() {
        assert!(!host.root.join(marked).exists(), "{marked}");
        assert!(host.root.join("moved").join(marked).is_file(), "{marked}");
        assert!(host.root.join(unmarked).is_file(), "{unmarked}");
    }

    make_awkward_host_files(&host.root);
    mark_awkward_host_files(&mut app, &host);
    app.execute("files.download_prompt", Vec::new()).unwrap();
    app.execute(
        "files.download_marked",
        vec![download.to_string_lossy().into_owned()],
    )
    .unwrap();
    wait_until(
        &mut app,
        "the awkward host download did not finish",
        |app| files_idle(app) && !app.transfer_running(),
    );
    let said = status_line(&mut app);
    assert!(
        said.contains("9 copied, 0 skipped, 0 failed, 0 not started"),
        "{said}"
    );
    for (marked, unmarked) in awkward_names() {
        assert!(download.join(marked).is_file(), "{marked}");
        assert!(!download.join(unmarked).exists(), "{unmarked}");
        assert!(host.root.join(unmarked).is_file(), "{unmarked}");
    }
}

/// Two independent host backends, with the clipboard passed as in Desk::activate.
fn relay_pair(tag: &str) -> (Arc<DirFiles>, App, Arc<DirFiles>, App) {
    let (from, mut source) = test_workspace(&format!("{tag}-from"));
    let (to, mut target) = test_workspace(&format!("{tag}-to"));
    for (id, app) in [(1, &mut source), (2, &mut target)] {
        app.desk.id = id;
        let ws = app.remote.workspace.as_mut().unwrap();
        ws.windows = cfg!(windows);
        if cfg!(windows) {
            ws.root = "/C:/p".into();
        }
        app.execute("panel.toggle_files", vec![]).unwrap();
        wait_until(app, "host tree not ready", |app| {
            crate::tests::screen(app).contains("README.md")
        });
        press(app, KeyCode::End);
        press(app, KeyCode::Up);
        assert_eq!(
            app.panes[&app.docks.files].file_selection(),
            [app.files_root().join("src")]
        );
    }
    for _ in 0..2 {
        press(&mut source, KeyCode::Char(' '));
    }
    assert!(source.panes[&source.docks.files]
        .menu()
        .iter()
        .any(|i| i.command.as_str() == "files.copy"));
    source.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(!source.can_paste_files());
    target.desk.clipboard = source.desk.clipboard.take();
    source.desk.parked = true;
    assert!(
        !target.can_paste_files(),
        "overlapping roots of the same host"
    );
    let ws = target.remote.workspace.as_mut().unwrap();
    ws.key = "build".into();
    ws.destination = "ci@build".into();
    assert!(target.can_paste_files());
    (from, source, to, target)
}

fn settle_relay(source: &mut App, target: &mut App) -> Arc<robotou_core::TransferStatus> {
    wait_until(target, "the relay did not finish", |target| {
        source.tick();
        !target.transfer_running() && files_idle(source) && files_idle(target)
    });
    target.last_transfer_status().unwrap()
}

#[test]
fn remote_relay_uses_both_live_hosts_never_the_cache_and_keeps_the_clipboard() {
    let (from, mut source, to, mut target) = relay_pair("relay-copy");
    let cache = source.files_root().join("README.md");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, "stale cache").unwrap();
    std::fs::create_dir_all(from.root.join("src/empty")).unwrap();
    std::fs::create_dir_all(from.root.join("src/.git")).unwrap();
    std::fs::write(from.root.join("src/.git/private"), "excluded").unwrap();
    std::fs::write(from.root.join("src/.hidden"), "included").unwrap();
    target.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
    let review = crate::confirm::asked(&target);
    for label in ["deb@dev:", "ci@build:", "src", "README.md"] {
        assert!(review.contains(label), "{review}");
    }
    assert!(!review.contains(source.files_root().to_str().unwrap()));
    target.answer_confirm(false);
    assert!(!target.transfer_running());
    assert!(!to.root.join("src/README.md").exists());
    target.execute("files.paste", vec![]).unwrap();
    target.answer_confirm(true);
    assert!(target.transfer_running(), "{}", message(&target));
    let status = settle_relay(&mut source, &mut target);
    assert_eq!(status.counts.copied, 3, "{status:?}");
    assert_eq!(host_text(&to, "src/README.md"), "remote readme\n");
    assert_eq!(host_text(&to, "src/src/.hidden"), "included");
    assert!(to.root.join("src/src/empty").is_dir());
    assert!(!to.root.join("src/src/.git").exists());
    assert_eq!(host_text(&from, "README.md"), "remote readme\n");
    assert_eq!(std::fs::read_to_string(cache).unwrap(), "stale cache");
    assert!(!target.files_root().join("src/README.md").exists());
    assert!(target.can_paste_files());
    assert_eq!(
        source
            .remote
            .workspace
            .as_ref()
            .unwrap()
            .copies
            .not_on_host(),
        0
    );
}

#[test]
fn remote_relay_rechecks_both_workspaces_and_rejects_dirty_sources() {
    let (_from, mut source, to, mut target) = relay_pair("relay-dirty");
    target.execute("files.paste", vec![]).unwrap();
    target.remote.workspace.as_mut().unwrap().key = "other".into();
    target.answer_confirm(true);
    assert!(!target.transfer_running());
    target.remote.workspace.as_mut().unwrap().key = "build".into();
    target.execute("files.paste", vec![]).unwrap();
    open_main(&mut source);
    source
        .execute("editor.insert_text", vec!["unsaved".into()])
        .unwrap();
    target.answer_confirm(true);
    let status = settle_relay(&mut source, &mut target);
    assert!(
        status.message.as_deref().unwrap().contains("Save and sync"),
        "{status:?}"
    );
    assert!(!to.root.join("src/src").exists());
    target.execute("files.paste", vec![]).unwrap();
    source.workspace_changed();
    target.answer_confirm(true);
    assert!(!target.can_paste_files());
    assert!(!target.transfer_running());
    assert!(!to.root.join("src/README.md").exists());
}

#[test]
fn remote_relay_conflict_shows_both_hosts_and_revocation_cancels_the_job() {
    let (from, mut source, to, mut target) = relay_pair("relay-conflict");
    std::fs::create_dir(to.root.join("src/src")).unwrap();
    // Both targets conflict, regardless of the inventory's platform-specific sort order.
    std::fs::write(to.root.join("src/README.md"), "keep readme").unwrap();
    std::fs::write(to.root.join("src/src/main.rs"), "keep this").unwrap();
    target.execute("files.paste", vec![]).unwrap();
    target.answer_confirm(true);
    wait_until(&mut target, "missing conflict", |app| {
        source.tick();
        matches!(app.mode, Mode::TransferConfirm(_)) || !app.transfer_running()
    });
    let screen = crate::tests::screen(&mut target);
    assert!(matches!(target.mode, Mode::TransferConfirm(_)), "{screen}");
    for name in ["deb@dev:", "ci@build:"] {
        assert!(screen.contains(name), "{screen}");
    }
    assert!(!files_idle(&source));
    source.workspace_changed();
    let status = settle_relay(&mut source, &mut target);
    assert!(matches!(target.mode, Mode::Normal));
    assert_eq!(status.counts.copied, 0, "{status:?}");
    assert_eq!(host_text(&to, "src/src/main.rs"), "keep this");
    assert_eq!(host_text(&from, "src/main.rs"), "fn main() {}\n");
    assert_eq!(host_text(&to, "src/README.md"), "keep readme");
}

#[test]
fn remote_relay_requires_both_scoped_hosts_and_a_live_source() {
    let (from, mut source, to, mut target) = relay_pair("relay-no-fallback");
    for old in [&from, &to] {
        old.scoped_available.store(false, Ordering::SeqCst);
        target.execute("files.paste", vec![]).unwrap();
        target.answer_confirm(true);
        let status = settle_relay(&mut source, &mut target);
        assert_eq!(status.counts.copied, 0, "{status:?}");
        assert_eq!(status.unscanned_roots, 1);
        assert!(!to.root.join("src/src").exists());
        assert!(!to.root.join("src/README.md").exists());
        old.scoped_available.store(true, Ordering::SeqCst);
    }
    drop(source);
    assert!(!target.can_paste_files());
    assert!(target.execute("files.paste", vec![]).is_err());
}

#[test]
fn legacy_only_host_refuses_folder_transfer_without_legacy_copying() {
    use robotou_core::{
        Request, TransferCollisionPolicy, TransferOperation, TransferRequest, TransferRequestId,
    };

    let host = new_host("legacy-folder-transfer");
    host.scoped_available.store(false, Ordering::SeqCst);
    let mut app = remote_workspace_app(
        &scratch("legacy-folder-transfer-local"),
        &scratch("legacy-folder-transfer-cache"),
    );
    let parent = scratch("legacy-folder-transfer-source");
    let source = parent.join("folder");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("new.txt"), "must not use legacy store").unwrap();
    app.process_requests(vec![Request::StartTransfer(TransferRequest {
        id: TransferRequestId(501),
        workspace_generation: app.workspace_generation,
        mark_generation: None,
        collision_policy: TransferCollisionPolicy::Ask,
        operation: TransferOperation::Upload {
            sources: vec![source],
            destination: robotou_core::workspace_fs::RelPath::root(),
        },
    })]);
    wait_until(&mut app, "the old-host refusal did not finish", |app| {
        !app.transfer_running()
            && app.last_transfer_status().is_some_and(|status| {
                status
                    .message
                    .as_deref()
                    .is_some_and(|message| message.contains("host robotou is too old"))
            })
    });
    assert!(!host.root.join("folder").exists());
    assert_eq!(host.stores.load(Ordering::SeqCst), 0);
}

#[cfg(unix)]
#[test]
fn fake_scoped_host_folder_upload_download_and_cancel_are_end_to_end() {
    use robotou_core::{
        Request, TransferCollisionPolicy, TransferOperation, TransferRequest, TransferRequestId,
    };
    use std::os::unix::fs::symlink;

    fn wait_transfer_after(
        app: &mut App,
        previous: Option<robotou_core::TransferJobRef>,
    ) -> Arc<robotou_core::TransferStatus> {
        let start = Instant::now();
        loop {
            app.tick();
            if !app.transfer_running() {
                if let Some(status) = app.last_transfer_status() {
                    if Some(status.job) != previous {
                        return status;
                    }
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "transfer did not finish"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn wait_conflict(app: &mut App) {
        let start = Instant::now();
        while !matches!(app.mode, Mode::TransferConfirm(_)) {
            app.tick();
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "conflict did not appear"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    let host = new_host("scoped-folder-e2e");
    let mut app = remote_workspace_app(
        &scratch("scoped-folder-e2e-local"),
        &scratch("scoped-folder-e2e-cache"),
    );
    let source_parent = scratch("scoped-folder-e2e-source");
    let real = source_parent.join("real");
    std::fs::create_dir_all(real.join("nested")).unwrap();
    std::fs::write(real.join("a.txt"), "uploaded-a").unwrap();
    std::fs::write(real.join("nested/z.txt"), "uploaded-z").unwrap();
    symlink("a.txt", real.join("inside-link")).unwrap();
    let selected = source_parent.join("selected");
    symlink(&real, &selected).unwrap();

    let previous = app.last_transfer_status().map(|status| status.job);
    app.process_requests(vec![Request::StartTransfer(TransferRequest {
        id: TransferRequestId(502),
        workspace_generation: app.workspace_generation,
        mark_generation: None,
        collision_policy: TransferCollisionPolicy::OverwriteExisting,
        operation: TransferOperation::Upload {
            sources: vec![selected],
            destination: robotou_core::workspace_fs::RelPath::root(),
        },
    })]);
    let uploaded = wait_transfer_after(&mut app, previous);
    assert_eq!((uploaded.counts.copied, uploaded.counts.failed), (2, 0));
    assert_eq!(
        std::fs::read_to_string(host.root.join("selected/a.txt")).unwrap(),
        "uploaded-a"
    );
    assert_eq!(
        std::fs::read_to_string(host.root.join("selected/nested/z.txt")).unwrap(),
        "uploaded-z"
    );
    assert!(!host.root.join("selected/inside-link").exists());
    assert!(uploaded
        .message
        .as_deref()
        .is_some_and(|message| message.contains("1 link/junction")));

    let download = scratch("scoped-folder-e2e-download");
    let previous = Some(uploaded.job);
    app.process_requests(vec![Request::StartTransfer(TransferRequest {
        id: TransferRequestId(503),
        workspace_generation: app.workspace_generation,
        mark_generation: None,
        collision_policy: TransferCollisionPolicy::Ask,
        operation: TransferOperation::Download {
            sources: vec![robotou_core::workspace_fs::RelPath::parse("selected").unwrap()],
            destination: download.clone(),
            intent: robotou_core::TransferDestinationIntent::Container,
        },
    })]);
    let downloaded = wait_transfer_after(&mut app, previous);
    assert_eq!((downloaded.counts.copied, downloaded.counts.failed), (2, 0));
    assert_eq!(
        std::fs::read_to_string(download.join("selected/nested/z.txt")).unwrap(),
        "uploaded-z"
    );

    std::fs::write(download.join("selected/a.txt"), "keep-local").unwrap();
    let previous = Some(downloaded.job);
    app.process_requests(vec![Request::StartTransfer(TransferRequest {
        id: TransferRequestId(504),
        workspace_generation: app.workspace_generation,
        mark_generation: None,
        collision_policy: TransferCollisionPolicy::Ask,
        operation: TransferOperation::Download {
            sources: vec![robotou_core::workspace_fs::RelPath::parse("selected").unwrap()],
            destination: download.clone(),
            intent: robotou_core::TransferDestinationIntent::Container,
        },
    })]);
    wait_conflict(&mut app);
    assert!(app.transfer_reserves_local_path(&download.join("selected/a.txt")));
    assert!(!app.transfer_reserves_local_path(&download.with_extension("unrelated")));
    assert!(app.jobs.last().unwrap().cancel());
    let cancelled = wait_transfer_after(&mut app, previous);
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!(cancelled.counts.not_started, 2);
    assert_eq!(
        std::fs::read_to_string(download.join("selected/a.txt")).unwrap(),
        "keep-local"
    );
}

#[test]
fn fake_checked_writes_accept_shorter_empty_and_longer_overwrites() {
    let host = new_host("fake-checked-write-limits");
    let path = robotou_core::scoped_fs::ScopedPath::from_names(
        ["overwrite.bin"],
        robotou_core::scoped_fs::EndpointPlatform::Unix,
        robotou_core::scoped_fs::ScopedPath::DEFAULT_MAX_BYTES,
    )
    .unwrap();
    std::fs::write(host.root.join("overwrite.bin"), b"a longer original").unwrap();

    for replacement in [
        b"x".as_slice(),
        b"".as_slice(),
        b"a longer replacement value".as_slice(),
    ] {
        let observed = robotou_remote::RemoteFiles::scoped_fetch(
            &*host,
            &path,
            robotou_server::scoped_files::MAX_SCOPED_FILE,
        )
        .unwrap()
        .version;
        robotou_remote::RemoteFiles::scoped_store(
            &*host,
            &path,
            replacement,
            robotou_remote::Base::Version(observed),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(host.root.join("overwrite.bin")).unwrap(),
            replacement
        );
    }
}

#[test]
fn remote_create_upload_and_download_use_the_workspace_owner() {
    let (host, mut app) = test_workspace("owned-tree-operations");
    app.execute("files.new_folder", vec!["made".into()])
        .unwrap();
    wait_until(&mut app, "the host folder was not created", |app| {
        host.root.join("made").is_dir() && files_idle(app)
    });
    app.execute("files.new_file", vec!["made/empty.txt".into()])
        .unwrap();
    wait_until(&mut app, "the host file was not created", |app| {
        host.root.join("made/empty.txt").is_file() && files_idle(app)
    });

    let source = scratch("owned-tree-upload").join("sent.txt");
    std::fs::write(&source, "through the owner\n").unwrap();
    let target = app.files_root().join("made/sent.txt");
    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Upload {
        source,
        target: target.clone(),
        overwrite: false,
    });
    wait_until(&mut app, "the upload did not finish", |app| {
        host.root.join("made/sent.txt").is_file() && files_idle(app)
    });

    let downloaded = scratch("owned-tree-download").join("received.txt");
    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Download {
        source: target,
        target: downloaded.clone(),
        overwrite: false,
    });
    wait_until(&mut app, "the download did not finish", |app| {
        downloaded.is_file() && files_idle(app)
    });
    assert_eq!(
        std::fs::read_to_string(downloaded).unwrap(),
        "through the owner\n"
    );
}

#[test]
fn a_save_during_delete_is_kept_after_the_host_file_is_gone() {
    let (host, mut app) = test_workspace("delete-save-race");
    let copy = open_main(&mut app);
    host.hold_removes.store(true, Ordering::SeqCst);
    app.execute(
        "files.delete_now",
        vec![copy.to_string_lossy().into_owned()],
    )
    .unwrap();
    wait_until(&mut app, "the delete did not start", |_| {
        host.remove_started.load(Ordering::SeqCst)
    });

    insert_and_save(&mut app, "// saved during delete\n");
    host.hold_removes.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the delete did not finish", |app| files_idle(app));
    assert!(!host.root.join("src/main.rs").exists());
    assert_eq!(
        std::fs::read_to_string(&copy).unwrap(),
        "// saved during delete\nfn main() {}\n"
    );
    assert!(matches!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::Conflict { .. })
    ));
    assert!(is_open(&app, &copy));
}

fn make_conflict_with_tree_upload(app: &mut App, copy: &std::path::Path) {
    app.execute(
        "editor.insert_text",
        vec!["saved before resolving\n".into()],
    )
    .unwrap();
    let source = scratch("conflicting-upload").join("main.rs");
    std::fs::write(&source, "host's conflicting text\n").unwrap();
    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Upload {
        source,
        target: copy.to_path_buf(),
        overwrite: true,
    });
    settle_files(app);
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(app);
    assert!(matches!(
        state_of(app, "src/main.rs"),
        Some(crate::remote_files::CopyState::Conflict { .. })
    ));
}

#[test]
fn a_change_on_the_host_is_a_conflict_and_nothing_is_overwritten() {
    let host = new_host("conflict");
    let mut app = remote_workspace_app(&scratch("local-f"), &scratch("cache-f"));
    let copy = app.files_root().join("src").join("main.rs");
    app.open_file(copy.clone());
    editor_text(&mut app, &copy);
    std::fs::write(host.root.join("src/main.rs"), "fn theirs() {}\n").unwrap();
    app.execute("editor.insert_text", vec!["// mine\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);

    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "fn theirs() {}\n",
        "the host's change is kept"
    );
    assert_eq!(
        std::fs::read_to_string(&copy).unwrap(),
        "// mine\nfn main() {}\n",
        "and so is mine"
    );
    assert!(matches!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::Conflict { .. })
    ));
    let line = status_line(&mut app);
    assert!(
        line.contains("NOT saved to the host") || line.contains("1 not on host"),
        "{line}"
    );

    // Saving again does not try to overwrite; revert takes the host's file.
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "fn theirs() {}\n"
    );
    app.execute("remote.revert", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(editor_text(&mut app, &copy), "fn theirs() {}\n");
    assert_eq!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::OnHost)
    );
}

/// The host's watch saw an open copy change (M8-3b): shown when nothing is unsaved here; with
/// unsaved changes left alone, and saving finds the host's change.
#[test]
fn an_open_copy_follows_the_host_unless_it_has_unsaved_changes() {
    let host = new_host("follow");
    let mut app = remote_workspace_app(&scratch("local-fol"), &scratch("cache-fol"));
    let copy = app.files_root().join("src").join("main.rs");
    app.open_file(copy.clone());
    let first = editor_text(&mut app, &copy);
    let changed = |app: &mut App| {
        app.execute("files.changed", vec![copy.to_string_lossy().into_owned()])
            .unwrap();
        settle_files(app);
    };

    // Nothing changed on the host (robotou's own save, say): the text stays.
    changed(&mut app);
    assert_eq!(editor_text(&mut app, &copy), first);

    // Changed there: shown here, and the copy is the host's file again.
    std::fs::write(host.root.join("src/main.rs"), "fn theirs() {}\n").unwrap();
    changed(&mut app);
    assert_eq!(editor_text(&mut app, &copy), "fn theirs() {}\n");
    assert_eq!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::OnHost)
    );

    // With unsaved changes here it is left alone, and saving finds the host's change.
    app.execute("editor.insert_text", vec!["// mine\n".into()])
        .unwrap();
    std::fs::write(host.root.join("src/main.rs"), "fn third() {}\n").unwrap();
    changed(&mut app);
    assert_eq!(editor_text(&mut app, &copy), "// mine\nfn theirs() {}\n");
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "fn third() {}\n",
        "the host's change is kept"
    );
    assert!(matches!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::Conflict { .. })
    ));
}

#[test]
fn overwrite_replaces_the_hosts_file_after_a_conflict() {
    let host = new_host("overwrite");
    let mut app = remote_workspace_app(&scratch("local-g"), &scratch("cache-g"));
    let copy = app.files_root().join("src").join("main.rs");
    app.open_file(copy.clone());
    editor_text(&mut app, &copy);
    std::fs::write(host.root.join("src/main.rs"), "fn theirs() {}\n").unwrap();
    app.execute("editor.insert_text", vec!["// mine\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    app.execute("remote.overwrite", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "// mine\nfn main() {}\n"
    );
    assert_eq!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::OnHost)
    );
}

#[test]
fn gate_review_a_save_after_starting_revert_of_a_conflict_is_not_erased() {
    let (host, mut app) = test_workspace("conflict-revert-generation");
    let copy = open_main(&mut app);
    make_conflict_with_tree_upload(&mut app, &copy);

    host.fetch_started.store(false, Ordering::SeqCst);
    host.hold_fetches.store(true, Ordering::SeqCst);
    app.execute("remote.revert", Vec::new()).unwrap();
    wait_until(&mut app, "revert did not read the host", |_| {
        host.fetch_started.load(Ordering::SeqCst)
    });
    insert_and_save(&mut app, "SAVED AFTER REVERT STARTED\n");
    let saved = std::fs::read(&copy).unwrap();

    host.hold_fetches.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    assert_eq!(
        std::fs::read(&copy).unwrap(),
        saved,
        "revert erased text saved after it started"
    );
}

#[test]
fn gate_review_a_save_after_starting_overwrite_of_a_conflict_is_sent() {
    let (host, mut app) = test_workspace("conflict-overwrite-generation");
    let copy = open_main(&mut app);
    make_conflict_with_tree_upload(&mut app, &copy);

    host.store_started.store(false, Ordering::SeqCst);
    host.hold_saves.store(true, Ordering::SeqCst);
    app.execute("remote.overwrite", Vec::new()).unwrap();
    wait_until(&mut app, "overwrite did not read the saved text", |_| {
        host.store_started.load(Ordering::SeqCst)
    });
    insert_and_save(&mut app, "SAVED AFTER OVERWRITE STARTED\n");
    let saved = std::fs::read(&copy).unwrap();

    host.hold_saves.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    assert_eq!(std::fs::read(host.root.join("src/main.rs")).unwrap(), saved);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.open_file(copy.clone());
    editor_text(&mut app, &copy);
    settle_files(&mut app);
    assert_eq!(std::fs::read(&copy).unwrap(), saved);
}

#[test]
fn a_failed_save_keeps_the_text_survives_closing_and_push_sends_it() {
    let host = new_host("offline");
    let local = scratch("local-h");
    let cache = scratch("cache-h");
    let mut app = remote_workspace_app(&local, &cache);
    let copy = app.files_root().join("src").join("main.rs");
    app.open_file(copy.clone());
    editor_text(&mut app, &copy);
    host.offline.store(true, Ordering::SeqCst);
    app.execute("editor.insert_text", vec!["// offline edit\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "fn main() {}\n"
    );
    assert!(matches!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::Unsent { .. })
    ));
    assert!(status_line(&mut app).contains("1 not on host"));

    // Quit and start again (a new app on the same cache): the journal remembers the copy is
    // unsent, and opening it keeps the copy instead of fetching over it.
    app.execute("remote.close", Vec::new()).unwrap();
    drop(app);
    let mut app = remote_workspace_app(&local, &cache);
    // Opening the workspace tries to send the queued save at once; the host is still offline, so
    // let that attempt fail before going on (a push while it runs would skip the file).
    settle_files(&mut app);
    assert!(status_line(&mut app).contains("1 not on host"));
    let fetches = host.fetches.lock().unwrap().len();
    app.open_file(copy.clone());
    assert!(editor_text(&mut app, &copy).starts_with("// offline edit\n"));
    assert_eq!(
        host.fetches.lock().unwrap().len(),
        fetches,
        "not fetched over"
    );

    host.offline.store(false, Ordering::SeqCst);
    app.execute("remote.push", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "// offline edit\nfn main() {}\n"
    );
    assert_eq!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::OnHost)
    );
}

fn start_rename(app: &mut App, from: &str, to: &str) {
    app.execute("files.rename", vec![from.into(), "--to".into(), to.into()])
        .unwrap();
}

/// Asks the files panel for `files.rename`/`files.move` with `args` and waits for its answer.
fn move_on_host(app: &mut App, command: &str, args: &[&str]) -> String {
    app.status = None;
    app.execute(command, args.iter().map(|a| a.to_string()).collect())
        .unwrap();
    let start = Instant::now();
    loop {
        let said = message(app);
        if said.contains("moved") || said.contains("kept as") {
            return said;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{said}");
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn is_open(app: &App, path: &std::path::Path) -> bool {
    app.panes.values().any(|p| p.open_file_text(path).is_some())
}

#[test]
fn an_open_file_follows_a_rename_on_the_host_and_saves_to_the_new_place() {
    let host = new_host("rename-open");
    let mut app = remote_workspace_app(&scratch("local-mv1"), &scratch("cache-mv1"));
    let old = app.files_root().join("src").join("main.rs");
    let new = app.files_root().join("src").join("app.rs");
    app.open_file(old.clone());
    editor_text(&mut app, &old);

    let said = move_on_host(&mut app, "files.rename", &["src/main.rs", "--to", "app.rs"]);
    assert!(said.starts_with("moved "), "{said}");
    assert!(!old.exists() && new.is_file());
    assert!(is_open(&app, &new) && !is_open(&app, &old));
    assert_eq!(state_of(&app, "src/main.rs"), None);
    assert_eq!(
        state_of(&app, "src/app.rs"),
        Some(crate::remote_files::CopyState::OnHost)
    );

    app.execute("editor.insert_text", vec!["// after the move\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/app.rs")).unwrap(),
        "// after the move\nfn main() {}\n"
    );
    assert!(!host.root.join("src/main.rs").exists(), "not made again");
    assert!(!old.exists(), "no copy at the old place");
    assert_eq!(
        state_of(&app, "src/app.rs"),
        Some(crate::remote_files::CopyState::OnHost),
        "no false conflict"
    );
    assert_eq!(host.fetches.lock().unwrap().len(), 1, "not fetched again");
}

#[test]
fn a_folder_move_takes_a_file_with_unsaved_text_along_and_leaves_a_sibling_with_a_common_prefix() {
    let host = new_host("move-folder");
    std::fs::create_dir_all(host.root.join("src2")).unwrap();
    std::fs::write(host.root.join("src2/other.rs"), "fn other() {}\n").unwrap();
    std::fs::create_dir_all(host.root.join("lib")).unwrap();
    let mut app = remote_workspace_app(&scratch("local-mv2"), &scratch("cache-mv2"));
    let root = app.files_root();
    let (old, sibling) = (root.join("src/main.rs"), root.join("src2/other.rs"));
    let new = root.join("lib/src/main.rs");
    for path in [&old, &sibling] {
        app.open_file(path.clone());
        editor_text(&mut app, path);
    }
    app.open_file(old.clone());
    app.execute("editor.insert_text", vec!["// unsaved\n".into()])
        .unwrap();

    let said = move_on_host(&mut app, "files.move", &["src", "--into", "lib"]);
    assert!(said.starts_with("moved "), "{said}");
    assert!(new.is_file(), "the copy is at the new place");
    assert!(!old.exists(), "the copy left the old place");
    // Windows may keep the folder, empty.
    let left = std::fs::read_dir(root.join("src")).map_or(0, |dir| dir.count());
    assert_eq!(left, 0, "something is left in the old folder");
    assert!(cfg!(windows) || !root.join("src").exists());
    assert_eq!(
        std::fs::read_to_string(&new).unwrap(),
        "fn main() {}\n",
        "the copy on disk is the host's file"
    );
    assert!(editor_text(&mut app, &new).starts_with("// unsaved\n"));
    assert!(sibling.is_file() && is_open(&app, &sibling));
    assert!(state_of(&app, "src2/other.rs").is_some());
    assert!(state_of(&app, "lib/src/main.rs").is_some());

    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(host.root.join("lib/src/main.rs")).unwrap(),
        "// unsaved\nfn main() {}\n"
    );
    assert!(!host.root.join("src").exists());
}

#[test]
fn an_unsent_copy_moves_when_the_host_is_back_and_is_then_pushed_to_the_new_place() {
    let host = new_host("move-unsent");
    let (local, cache) = (scratch("local-mv3"), scratch("cache-mv3"));
    let mut app = remote_workspace_app(&local, &cache);
    let old = app.files_root().join("src").join("main.rs");
    app.open_file(old.clone());
    editor_text(&mut app, &old);
    host.offline.store(true, Ordering::SeqCst);
    app.execute("editor.insert_text", vec!["// offline\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    assert!(matches!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::Unsent { .. })
    ));
    host.offline.store(false, Ordering::SeqCst);

    let said = move_on_host(&mut app, "files.rename", &["src/main.rs", "--to", "run.rs"]);
    assert!(said.starts_with("moved "), "{said}");
    assert_eq!(state_of(&app, "src/main.rs"), None);
    assert!(matches!(
        state_of(&app, "src/run.rs"),
        Some(crate::remote_files::CopyState::Unsent { .. })
    ));
    let new = app.files_root().join("src").join("run.rs");
    assert!(editor_text(&mut app, &new).starts_with("// offline\n"));

    app.execute("remote.push", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/run.rs")).unwrap(),
        "// offline\nfn main() {}\n"
    );
    assert!(!host.root.join("src/main.rs").exists());
    assert_eq!(
        state_of(&app, "src/run.rs"),
        Some(crate::remote_files::CopyState::OnHost)
    );

    // The journal of the next start names the new path only.
    app.execute("remote.close", Vec::new()).unwrap();
    drop(app);
    let app = remote_workspace_app(&local, &cache);
    assert_eq!(
        state_of(&app, "src/run.rs"),
        Some(crate::remote_files::CopyState::OnHost)
    );
    assert_eq!(state_of(&app, "src/main.rs"), None);
}

#[test]
fn an_older_copy_at_the_new_place_is_replaced_but_one_with_unsent_changes_is_kept() {
    let host = new_host("move-stale");
    std::fs::write(host.root.join("a.txt"), "moved\n").unwrap();
    std::fs::write(host.root.join("b.txt"), "moved\n").unwrap();
    let mut app = remote_workspace_app(&scratch("local-mv4"), &scratch("cache-mv4"));
    let root = app.files_root();
    // Left from earlier files of these names: `old.txt` is the host's, `kept.txt` was not sent.
    let stale = |app: &mut App, name: &str, state: crate::remote_files::CopyState| {
        std::fs::write(root.join(name), "stale\n").unwrap();
        let ws = app.remote.workspace.as_mut().unwrap();
        ws.copies.entries.insert(
            name.to_string(),
            crate::remote_files::CopyEntry {
                base: robotou_remote::Version::of(b"stale\n", Some(7)),
                new_file: false,
                state,
            },
        );
    };
    stale(&mut app, "x.txt", crate::remote_files::CopyState::OnHost);
    stale(
        &mut app,
        "y.txt",
        crate::remote_files::CopyState::Unsent {
            why: "offline".into(),
        },
    );
    for name in ["a.txt", "b.txt"] {
        app.open_file(root.join(name));
        editor_text(&mut app, &root.join(name));
    }

    move_on_host(&mut app, "files.rename", &["a.txt", "--to", "x.txt"]);
    assert_eq!(
        std::fs::read_to_string(root.join("x.txt")).unwrap(),
        "moved\n"
    );
    assert!(!root.join("x.txt.robotou-kept").exists());

    let said = move_on_host(&mut app, "files.rename", &["b.txt", "--to", "y.txt"]);
    assert!(!said.starts_with("not moved"), "{said}");
    wait_for_message(&mut app, "kept as y.txt.robotou-kept");
    assert_eq!(
        std::fs::read_to_string(root.join("y.txt")).unwrap(),
        "moved\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("y.txt.robotou-kept")).unwrap(),
        "stale\n"
    );
    assert!(matches!(
        state_of(&app, "y.txt.robotou-kept"),
        Some(crate::remote_files::CopyState::Conflict { .. })
    ));
    app.execute("remote.push", Vec::new()).unwrap();
    settle_files(&mut app);
    assert!(!host.root.join("y.txt.robotou-kept").exists(), "not sent");
    assert_eq!(
        state_of(&app, "y.txt"),
        Some(crate::remote_files::CopyState::OnHost)
    );
}

#[test]
fn files_saved_here_only_are_kept_by_a_move_and_open_ones_follow() {
    let host = new_host("move-untracked");
    std::fs::write(host.root.join("a.txt"), "moved\n").unwrap();
    let mut app = remote_workspace_app(&scratch("local-mv8"), &scratch("cache-mv8"));
    let root = app.files_root();
    app.open_file(root.join("a.txt"));
    editor_text(&mut app, &root.join("a.txt"));
    // No journal entry: the text is nowhere else.
    std::fs::write(root.join("x.txt"), "only here\n").unwrap();
    move_on_host(&mut app, "files.rename", &["a.txt", "--to", "x.txt"]);
    wait_for_message(&mut app, "kept as x.txt.robotou-kept");
    assert_eq!(
        std::fs::read_to_string(root.join("x.txt.robotou-kept")).unwrap(),
        "only here\n"
    );

    // An empty folder of that name, left by an earlier move, is not kept.
    std::fs::create_dir(root.join("y.txt")).unwrap();
    move_on_host(&mut app, "files.rename", &["x.txt", "--to", "y.txt"]);
    assert_eq!(
        std::fs::read_to_string(root.join("y.txt")).unwrap(),
        "moved\n"
    );
    assert!(!root.join("y.txt.robotou-kept").exists());

    // An open file loses its entry and its copy on disk: its buffer still follows.
    let (old, new) = (root.join("src/main.rs"), root.join("code/main.rs"));
    app.open_file(old.clone());
    editor_text(&mut app, &old);
    app.execute("editor.insert_text", vec!["// mine\n".into()])
        .unwrap();
    let ws = app.remote.workspace.as_mut().unwrap();
    ws.copies.entries.remove("src/main.rs");
    std::fs::remove_file(&old).unwrap();
    move_on_host(&mut app, "files.rename", &["src", "--to", "code"]);
    assert!(is_open(&app, &new) && !is_open(&app, &old));
    assert!(editor_text(&mut app, &new).starts_with("// mine\n"));
}

#[test]
fn a_move_waits_for_a_diff_at_its_source() {
    let (_, mut app) = test_workspace("move-diff");
    open_main(&mut app);
    app.execute("remote.diff", Vec::new()).unwrap();

    let said = move_on_host(&mut app, "files.rename", &["src", "--to", "code"]);
    assert!(said.contains("being fetched or saved"), "{said}");
    assert!(app.files_root().join("src").is_dir());
    assert!(!app.files_root().join("code").exists());
}

#[test]
fn a_move_waits_while_a_file_under_it_is_being_saved() {
    let host = new_host("move-busy");
    let mut app = remote_workspace_app(&scratch("local-mv5"), &scratch("cache-mv5"));
    let old = app.files_root().join("src").join("main.rs");
    app.open_file(old.clone());
    editor_text(&mut app, &old);
    host.hold_saves.store(true, Ordering::SeqCst);
    app.execute("editor.insert_text", vec!["// slow\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();

    let said = move_on_host(&mut app, "files.rename", &["src", "--to", "code"]);
    assert!(said.contains("being fetched or saved"), "{said}");
    assert!(host.root.join("src").is_dir() && !host.root.join("code").exists());

    host.hold_saves.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "// slow\nfn main() {}\n"
    );
    let said = move_on_host(&mut app, "files.rename", &["src", "--to", "code"]);
    assert!(said.starts_with("moved "), "{said}");
    assert!(is_open(
        &app,
        &app.files_root().join("code").join("main.rs")
    ));
}

#[test]
fn a_move_waits_for_a_save_at_its_destination_and_keeps_that_copy() {
    let (host, mut app) = test_workspace("move-busy-destination");
    std::fs::write(host.root.join("a.txt"), "source\n").unwrap();
    std::fs::write(host.root.join("b.txt"), "destination\n").unwrap();
    let root = app.files_root();
    let (source, destination) = (root.join("a.txt"), root.join("b.txt"));
    for path in [&source, &destination] {
        open_copy(&mut app, path);
    }
    std::fs::remove_file(host.root.join("b.txt")).unwrap();
    host.hold_saves.store(true, Ordering::SeqCst);
    insert_and_save(&mut app, "only here\n");
    app.execute("editor.close_tab", Vec::new()).unwrap();
    assert!(!is_open(&app, &destination));

    let said = move_on_host(&mut app, "files.rename", &["a.txt", "--to", "b.txt"]);
    assert!(said.contains("being fetched or saved"), "{said}");
    assert!(host.root.join("a.txt").is_file());
    assert!(!host.root.join("b.txt").exists());
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "only here\ndestination\n"
    );

    host.hold_saves.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "only here\ndestination\n"
    );
    assert!(matches!(
        state_of(&app, "b.txt"),
        Some(crate::remote_files::CopyState::Conflict { .. })
    ));
}

fn start_move_with_reply_held(app: &mut App, host: &DirFiles) -> (PathBuf, PathBuf) {
    let old = open_main(app);
    let new = app.files_root().join("code/main.rs");
    host.hold_move_replies.store(true, Ordering::SeqCst);
    start_rename(app, "src", "code");
    wait_until(app, "the host did not move the folder", |app| {
        app.remote_path_held(&old) && host.root.join("code/main.rs").is_file()
    });
    (old, new)
}

#[test]
fn a_save_during_a_move_is_sent_to_the_new_place_without_a_watch_overwriting_it() {
    let (host, mut app) = test_workspace("move-race");
    host.hold_saves.store(true, Ordering::SeqCst);
    let (_, new) = start_move_with_reply_held(&mut app, &host);

    insert_and_save(&mut app, "// racing\n");
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().file_ops.busy(),
        (0, 0),
        "the save waits for the move"
    );

    host.hold_move_replies.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the copy did not follow the move", |app| {
        is_open(app, &new) && move_idle(app)
    });
    app.execute("files.changed", vec![new.to_string_lossy().into_owned()])
        .unwrap();
    for _ in 0..5 {
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        std::fs::read_to_string(&new).unwrap(),
        "// racing\nfn main() {}\n",
        "the watch did not fetch over the saved copy"
    );

    host.hold_saves.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    assert_eq!(
        host_text(&host, "code/main.rs"),
        "// racing\nfn main() {}\n"
    );
    assert!(!host.root.join("src").exists());
    assert_eq!(
        state_of(&app, "code/main.rs"),
        Some(crate::remote_files::CopyState::OnHost)
    );
}

#[test]
fn a_connection_error_does_not_release_a_move_with_a_deferred_save() {
    let (host, mut app) = test_workspace("move-connection-race");
    let (old, new) = start_move_with_reply_held(&mut app, &host);

    host.offline.store(true, Ordering::SeqCst);
    app.open_file(app.files_root().join("README.md"));
    settle_files(&mut app);
    assert!(
        app.remote_path_held(&old),
        "an unrelated connection error must not retire the move"
    );

    host.offline.store(false, Ordering::SeqCst);
    host.hold_saves.store(true, Ordering::SeqCst);
    app.open_file(old.clone());
    insert_and_save(&mut app, "// saved during move\n");
    host.hold_move_replies.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the editor did not follow the move", |app| {
        is_open(app, &new) && move_idle(app)
    });

    app.execute("files.changed", vec![new.to_string_lossy().into_owned()])
        .unwrap();
    for _ in 0..5 {
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
    host.hold_saves.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    assert_eq!(
        std::fs::read_to_string(&new).unwrap(),
        "// saved during move\nfn main() {}\n"
    );
    assert_eq!(
        host_text(&host, "code/main.rs"),
        "// saved during move\nfn main() {}\n"
    );
}

#[test]
fn a_workspace_does_not_close_before_a_deferred_save_follows_its_move() {
    let (host, mut app) = test_workspace("move-close");
    let old = open_main(&mut app);
    host.hold_moves.store(true, Ordering::SeqCst);
    start_rename(&mut app, "src", "code");
    wait_until(&mut app, "the move was not held", |app| {
        app.remote_path_held(&old)
    });
    insert_and_save(&mut app, "// saved before close\n");

    app.execute("remote.close", Vec::new()).unwrap();
    assert!(
        app.remote.workspace.is_some(),
        "the close waits for the move"
    );
    assert!(message(&app).contains("wait for the operation"));

    host.hold_moves.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the move did not finish", |app| {
        !app.remote_path_held(&old)
    });
    settle_files(&mut app);
    assert_eq!(
        host_text(&host, "code/main.rs"),
        "// saved before close\nfn main() {}\n"
    );
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none());
}

#[test]
fn two_overwrites_cannot_replace_the_running_upload_seen_by_a_move() {
    let (host, mut app) = test_workspace("move-two-overwrites");
    open_main(&mut app);
    host.hold_saves.store(true, Ordering::SeqCst);
    app.execute("remote.overwrite", Vec::new()).unwrap();
    wait_until(&mut app, "the first overwrite did not start", |app| {
        app.remote.workspace.as_ref().unwrap().file_ops.busy().1 == 1
    });

    app.execute("remote.overwrite", Vec::new()).unwrap();
    assert!(
        message(&app).contains("wait for the operation"),
        "a second overwrite must not replace the first worker"
    );
    let said = move_on_host(&mut app, "files.rename", &["src/main.rs", "--to", "new.rs"]);
    assert!(said.contains("being fetched or saved"), "{said}");
    assert!(host.root.join("src/main.rs").is_file());
    assert!(!host.root.join("src/new.rs").exists());

    host.hold_saves.store(false, Ordering::SeqCst);
    settle_files(&mut app);
}

#[test]
fn a_save_during_a_failed_move_is_sent_to_the_old_place() {
    let (host, mut app) = test_workspace("move-failed-save");
    std::fs::write(host.root.join("a.txt"), "source\n").unwrap();
    let source = app.files_root().join("a.txt");
    open_copy(&mut app, &source);
    host.hold_moves.store(true, Ordering::SeqCst);
    start_rename(&mut app, "a.txt", "b.txt");
    wait_until(&mut app, "the move was not held", |app| {
        app.remote_path_held(&source)
    });
    insert_and_save(&mut app, "saved\n");
    std::fs::write(host.root.join("b.txt"), "in the way\n").unwrap();

    host.hold_moves.store(false, Ordering::SeqCst);
    wait_until(
        &mut app,
        "the failed move did not release its paths",
        |app| !app.remote_path_held(&source),
    );
    settle_files(&mut app);
    assert_eq!(host_text(&host, "a.txt"), "saved\nsource\n");
    assert_eq!(host_text(&host, "b.txt"), "in the way\n");
    assert_eq!(
        state_of(&app, "a.txt"),
        Some(crate::remote_files::CopyState::OnHost)
    );
}

#[test]
fn a_source_save_cannot_change_the_base_of_the_destination_copy_kept_aside() {
    let (host, mut app) = test_workspace("move-stayed-base");
    std::fs::write(host.root.join("a.txt"), "source\n").unwrap();
    std::fs::write(host.root.join("b.txt"), "destination\n").unwrap();
    let root = app.files_root();
    let (source, destination) = (root.join("a.txt"), root.join("b.txt"));
    open_copy(&mut app, &destination);
    let destination_base = app.remote.workspace.as_ref().unwrap().copies.entries["b.txt"].base;
    std::fs::remove_file(host.root.join("b.txt")).unwrap();
    app.execute("editor.insert_text", vec!["mine\n".into()])
        .unwrap();
    open_copy(&mut app, &source);

    host.hold_moves.store(true, Ordering::SeqCst);
    start_rename(&mut app, "a.txt", "b.txt");
    wait_until(&mut app, "the move was not held", |app| {
        app.remote_path_held(&source)
    });
    insert_and_save(&mut app, "saved source\n");
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().file_ops.busy(),
        (0, 0),
        "the source save waits"
    );

    host.hold_moves.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the move did not finish", |app| {
        !app.remote_path_held(&source) && host.root.join("b.txt").is_file()
    });
    settle_files(&mut app);
    assert_eq!(
        host_text(&host, "b.txt"),
        "saved source\nsource\n",
        "the source save follows the host move"
    );
    let kept = root.join("b.txt.robotou-kept");
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().copies.entries["b.txt.robotou-kept"].base,
        destination_base,
        "the source's save did not become the destination copy's base"
    );
    assert!(matches!(
        state_of(&app, "b.txt.robotou-kept"),
        Some(crate::remote_files::CopyState::Conflict { .. })
    ));
    app.open_file(kept.clone());
    assert!(editor_text(&mut app, &kept).starts_with("mine\n"));
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    assert_eq!(
        host_text(&host, "b.txt"),
        "saved source\nsource\n",
        "the unrelated destination copy cannot overwrite it"
    );
}

fn saved_while_move_reply_waits(tag: &str) -> (App, Arc<DirFiles>, PathBuf, PathBuf) {
    let (host, mut app) = test_workspace(tag);
    let (old, new) = start_move_with_reply_held(&mut app, &host);
    insert_and_save(&mut app, "// saved while moving\n");
    (app, host, old, new)
}

#[test]
fn quitting_waits_for_a_remote_file_result() {
    let (mut app, host, _, new) = saved_while_move_reply_waits("quit-file-operation");
    confirm_quit(&mut app);
    assert!(!app.quit, "the operation owner must not be dropped");
    assert!(message(&app).contains("wait for the operation"));

    host.hold_move_replies.store(false, Ordering::SeqCst);
    wait_until(
        &mut app,
        "the deferred save did not follow the move",
        |app| moved_save_done(app, &host),
    );
    assert!(is_open(&app, &new));
    confirm_quit(&mut app);
    assert!(app.quit);
}

#[test]
fn quitting_twice_leaves_a_move_the_host_never_answers_about() {
    let (mut app, host, old, _) = saved_while_move_reply_waits("quit-unanswered-move");
    host.offline.store(true, Ordering::SeqCst);
    host.lose_move_reply.store(true, Ordering::SeqCst);
    confirm_quit(&mut app);
    confirm_quit(&mut app);
    assert!(!app.quit, "the host may still answer");

    host.hold_move_replies.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the answer was not lost", |app| {
        message(app).contains("checking whether")
    });
    app.execute("app.quit", Vec::new()).unwrap();
    assert!(!app.quit);
    let asked = crate::confirm::asked(&app);
    assert!(asked.contains("has not said whether"), "{asked}");
    app.execute("app.quit", Vec::new()).unwrap();
    assert!(app.quit, "a host that is gone must not keep robotou open");

    // What was saved meanwhile is here, and the journal says that the host does not have it.
    assert!(std::fs::read_to_string(&old)
        .unwrap()
        .starts_with("// saved while moving\n"));
    let root = app.files_root();
    let (copies, problem) = crate::remote_files::Copies::load(&root);
    assert!(problem.is_none());
    assert_eq!(copies.not_on_host(), 1);
}

#[test]
fn switching_workspaces_waits_for_a_remote_file_result() {
    let (mut app, host, _, _) = saved_while_move_reply_waits("switch-file-operation");
    let other = scratch("switch-file-operation-other");
    app.execute("workspace.open", vec![other.to_string_lossy().into_owned()])
        .unwrap();
    assert!(!app.quit && app.switch_to.is_none());
    assert!(message(&app).contains("wait for the operation"));

    host.hold_move_replies.store(false, Ordering::SeqCst);
    wait_until(
        &mut app,
        "the deferred save did not follow the move",
        |app| moved_save_done(app, &host),
    );
    app.execute("workspace.open", vec![other.to_string_lossy().into_owned()])
        .unwrap();
    assert!(!app.quit && app.switch_to.is_none());
    assert!(message(&app).contains("code/main.rs"));
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.execute("workspace.open", vec![other.to_string_lossy().into_owned()])
        .unwrap();
    assert!(app.quit && app.switch_to.is_some());
}

#[test]
fn loading_a_session_waits_for_a_remote_file_result() {
    let (mut app, host, old, _) = saved_while_move_reply_waits("session-file-operation");
    let mut session = App::new_default().capture();
    session.tabs[0].name = "loaded after file operation".into();
    app.apply_session(session.clone());
    assert_ne!(app.ws.tabs[0].name, session.tabs[0].name);
    assert!(app.remote_path_held(&old));
    assert!(message(&app).contains("wait for the operation"));

    host.hold_move_replies.store(false, Ordering::SeqCst);
    wait_until(
        &mut app,
        "the deferred save did not follow the move",
        |app| moved_save_done(app, &host),
    );
    app.apply_session(session.clone());
    assert_ne!(app.ws.tabs[0].name, session.tabs[0].name);
    assert!(message(&app).contains("code/main.rs"));
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.apply_session(session.clone());
    assert_eq!(app.ws.tabs[0].name, session.tabs[0].name);
}

#[test]
fn a_lost_move_reply_is_reconciled_before_the_save_is_sent() {
    let (mut app, host, _, new) = saved_while_move_reply_waits("lost-move-reply");
    host.lose_move_reply.store(true, Ordering::SeqCst);
    host.hold_move_replies.store(false, Ordering::SeqCst);

    wait_until(&mut app, "the uncertain move was not reconciled", |app| {
        files_idle(app)
    });
    assert!(is_open(&app, &new));
    assert_eq!(
        host_text(&host, "code/main.rs"),
        "// saved while moving\nfn main() {}\n"
    );
    assert!(!host.root.join("src").exists());
}

#[test]
fn a_fetch_cannot_overwrite_text_saved_while_it_was_running() {
    let (host, mut app) = test_workspace("fetch-save-race");
    let file = open_main(&mut app);
    host.fetch_started.store(false, Ordering::SeqCst);
    host.hold_fetches.store(true, Ordering::SeqCst);
    app.execute("remote.revert", Vec::new()).unwrap();
    wait_until(&mut app, "the fetch did not start", |_| {
        host.fetch_started.load(Ordering::SeqCst)
    });

    insert_and_save(&mut app, "// newest\n");
    assert!(std::fs::read_to_string(&file)
        .unwrap()
        .starts_with("// newest"));
    host.hold_fetches.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the newest text did not reach the host", |_| {
        std::fs::read_to_string(host.root.join("src/main.rs"))
            .is_ok_and(|text| text.starts_with("// newest"))
    });
    assert!(std::fs::read_to_string(&file)
        .unwrap()
        .starts_with("// newest"));
}

#[test]
fn a_fetching_kept_name_cannot_erase_the_copy_put_aside() {
    let (host, mut app) = test_workspace("kept-fetch");
    std::fs::write(host.root.join("a.txt"), "source\n").unwrap();
    std::fs::write(host.root.join("b.txt"), "destination\n").unwrap();
    std::fs::write(host.root.join("b.txt.robotou-kept"), "unrelated\n").unwrap();
    let root = app.files_root();
    let (a, b) = (root.join("a.txt"), root.join("b.txt"));
    open_copy(&mut app, &b);
    host.offline.store(true, Ordering::SeqCst);
    insert_and_save(&mut app, "ONLY SAVED HERE\n");
    settle_files(&mut app);
    host.offline.store(false, Ordering::SeqCst);
    std::fs::remove_file(host.root.join("b.txt")).unwrap();
    open_copy(&mut app, &a);

    host.hold_moves.store(true, Ordering::SeqCst);
    start_rename(&mut app, "a.txt", "b.txt");
    host.fetch_started.store(false, Ordering::SeqCst);
    host.hold_fetches.store(true, Ordering::SeqCst);
    app.open_file(root.join("b.txt.robotou-kept"));
    wait_until(&mut app, "the kept-name fetch did not start", |_| {
        host.fetch_started.load(Ordering::SeqCst)
    });
    host.hold_moves.store(false, Ordering::SeqCst);
    host.hold_fetches.store(false, Ordering::SeqCst);
    // Let both workers answer before the app polls them; their reservations still apply one by one.
    std::thread::sleep(Duration::from_millis(20));
    wait_until(&mut app, "the move did not finish", |app| {
        !app.remote_path_held(&a)
    });

    let kept = root.join("b.txt.robotou-kept2");
    assert_eq!(
        std::fs::read_to_string(&kept).unwrap(),
        "ONLY SAVED HERE\ndestination\n"
    );
    settle_files(&mut app);
    assert_eq!(
        std::fs::read_to_string(&kept).unwrap(),
        "ONLY SAVED HERE\ndestination\n"
    );
}

#[test]
fn a_database_in_use_and_a_copy_that_cannot_move_stay_where_they_are_with_their_text() {
    let host = new_host("move-stay");
    std::fs::write(host.root.join("data.db"), "db\n").unwrap();
    let mut app = remote_workspace_app(&scratch("local-mv7"), &scratch("cache-mv7"));
    let root = app.files_root();
    let (db, main) = (root.join("data.db"), root.join("src").join("main.rs"));
    app.open_file(main.clone());
    editor_text(&mut app, &main);
    app.execute("editor.insert_text", vec!["// mine\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    app.record_copy(&db, robotou_remote::Version::of(b"db\n", Some(7)));
    std::fs::write(&db, "db\n").unwrap();
    app.remote
        .workspace
        .as_mut()
        .unwrap()
        .file_ops
        .record_database(db.clone());

    // The database is clean: it stays where it is and the move goes on.
    let said = move_on_host(&mut app, "files.rename", &["data.db", "--to", "moved.db"]);
    assert!(!said.starts_with("not moved"), "{said}");
    assert!(db.is_file() && !root.join("moved.db").exists());
    wait_for_message(&mut app, "database copy is in use");

    // Another file moved to the database's old name does not replace it.
    std::fs::write(host.root.join("other.txt"), "other\n").unwrap();
    app.open_file(root.join("other.txt"));
    editor_text(&mut app, &root.join("other.txt"));
    move_on_host(&mut app, "files.rename", &["other.txt", "--to", "data.db"]);
    wait_for_message(&mut app, "the local copy stays at the old place");
    assert_eq!(std::fs::read_to_string(&db).unwrap(), "db\n");
    assert!(root.join("other.txt").is_file());
    app.open_file(main.clone());

    // A file whose new place cannot be made (a file is where its folder would go): it stays,
    // with its text, and a save does not write the old name on the host.
    std::fs::create_dir_all(host.root.join("docs")).unwrap();
    std::fs::write(root.join("docs"), "in the way").unwrap();
    let said = move_on_host(&mut app, "files.move", &["src/main.rs", "--into", "docs"]);
    assert!(!said.starts_with("not moved"), "{said}");
    wait_for_message(&mut app, "the local copy stays at the old place");
    assert!(main.is_file() && is_open(&app, &main));
    assert!(matches!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::Conflict { .. })
    ));
    app.execute("editor.insert_text", vec!["// more\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    assert!(std::fs::read_to_string(&main)
        .unwrap()
        .starts_with("// mine\n// more\n"));
    assert!(!host.root.join("src/main.rs").exists(), "not made again");
    assert!(host.root.join("docs/main.rs").is_file());
}

#[test]
fn a_file_moved_to_a_retained_folder_does_not_displace_its_live_database() {
    let (host, mut app) = test_workspace("move-database-folder");
    std::fs::create_dir_all(host.root.join("d")).unwrap();
    std::fs::write(host.root.join("d/db.sqlite"), "database\n").unwrap();
    std::fs::write(host.root.join("other.txt"), "other\n").unwrap();
    let root = app.files_root();
    let database = root.join("d/db.sqlite");
    app.record_copy(
        &database,
        robotou_remote::Version::of(b"database\n", Some(7)),
    );
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    std::fs::write(&database, "database\n").unwrap();
    app.remote
        .workspace
        .as_mut()
        .unwrap()
        .file_ops
        .record_database(database.clone());

    move_on_host(&mut app, "files.rename", &["d", "--to", "e"]);
    wait_for_message(&mut app, "database copy is in use");
    assert!(
        database.is_file(),
        "the live database stays at its old path"
    );

    let other = root.join("other.txt");
    open_copy(&mut app, &other);
    move_on_host(&mut app, "files.rename", &["other.txt", "--to", "d"]);
    wait_for_message(&mut app, "the local copy stays at the old place");
    assert_eq!(std::fs::read_to_string(&database).unwrap(), "database\n");
    assert!(other.is_file());
    assert!(!root.join("d.robotou-kept").exists());
    assert!(app
        .remote
        .workspace
        .as_ref()
        .unwrap()
        .file_ops
        .has_database(&database));
}

#[test]
fn go_to_file_lists_the_remote_project() {
    new_host("goto");
    let local = scratch("local-c");
    std::fs::write(local.join("only-local.txt"), "").unwrap();
    let cache = scratch("cache-c");
    let mut app = remote_workspace_app(&local, &cache);
    app.execute("goto.file", Vec::new()).unwrap();
    wait_until(&mut app, "the goto list never loaded", |app| {
        app.palette_files.as_ref().is_some_and(|f| !f.is_loading())
    });
    let st = app.palette_files.as_ref().expect("listed");
    let files: Vec<String> = st
        .files
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        files,
        ["README.md", "src/main.rs"].map(|f| f.replace('/', std::path::MAIN_SEPARATOR_STR))
    );
}

fn open_marked_remote_palette_files(app: &mut App, marked: &[&str], active: &str) {
    app.execute("goto.file", Vec::new()).unwrap();
    wait_until(app, "the goto list never loaded", |app| {
        app.palette_files.as_ref().is_some_and(|f| !f.is_loading())
    });
    for label in marked {
        let row = match &app.mode {
            Mode::Palette(state) => state
                .rows
                .iter()
                .position(|row| row.label == *label)
                .unwrap(),
            _ => panic!(),
        };
        if let Mode::Palette(state) = &mut app.mode {
            state.selected = row;
        }
        press(app, KeyCode::Insert);
    }
    let row = match &app.mode {
        Mode::Palette(state) => state
            .rows
            .iter()
            .position(|row| row.label == active)
            .unwrap(),
        _ => panic!(),
    };
    if let Mode::Palette(state) = &mut app.mode {
        state.selected = row;
    }
    press(app, KeyCode::Enter);
}

#[test]
fn open_picker_fetches_only_marked_files_across_host_folders() {
    let (host, mut app) = test_workspace("open-picker-batch");
    app.execute("file.open_prompt", vec![]).unwrap();
    for (name, key) in [
        ("README.md", KeyCode::Insert),
        ("src/", KeyCode::Tab),
        ("main.rs", KeyCode::Insert),
    ] {
        wait_until(
            &mut app,
            "missing host path",
            |a| matches!(&a.mode,Mode::Palette(p) if p.rows.iter().any(|r|r.label.ends_with(name))),
        );
        let Mode::Palette(p) = &mut app.mode else {
            panic!()
        };
        assert!(p.picker.unwrap().remote);
        p.selected = p.rows.iter().position(|r| r.label.ends_with(name)).unwrap();
        p.path_unhighlighted = false;
        press(&mut app, key);
    }
    assert!(matches!(&app.mode,Mode::Palette(p) if p.marked_len()==2 && p.hidden_marks()==1));
    host.fetch_started.store(false, Ordering::SeqCst);
    press(&mut app, KeyCode::F(6));
    press(&mut app, KeyCode::Char('a'));
    assert!(
        matches!(&app.mode,Mode::Palette(p) if p.review_message().is_some() && p.marked_len()==2)
    );
    assert!(!host.fetch_started.load(Ordering::SeqCst));
    let readme = app.files_root().join("README.md");
    let main = app.files_root().join("src/main.rs");
    press(&mut app, KeyCode::Enter);
    wait_until(&mut app, "missing editor tabs", |a| {
        let pane = &a.panes[&a.focused_id()];
        files_idle(a)
            && pane.open_file_text(&readme).is_some()
            && pane.open_file_text(&main).is_some()
    });
    assert_eq!(app.panes[&app.focused_id()].sub_tab_count(), 2);
    app.add_paths_to_agent_draft(&[readme, main]).unwrap();
    let shown = crate::tests::screen(&mut app);
    assert!(
        shown.contains("@file README.md") && shown.contains("@file src/main.rs"),
        "{shown}"
    );
}

#[test]
fn a_remote_palette_batch_restores_the_selected_marked_file_after_fetches_finish() {
    let (host, mut app) = test_workspace("palette-batch-active");
    let main = open_main(&mut app);
    let readme = app.files_root().join("README.md");
    host.hold_fetches.store(true, Ordering::SeqCst);
    host.fetch_started.store(false, Ordering::SeqCst);

    open_marked_remote_palette_files(&mut app, &["README.md", "main.rs"], "main.rs");
    wait_until(&mut app, "the README fetch did not start", |_| {
        host.fetch_started.load(Ordering::SeqCst)
    });
    assert_eq!(app.panes[&app.focused_id()].location().unwrap().0, main);

    host.hold_fetches.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the palette batch did not finish", |app| {
        files_idle(app)
            && app
                .panes
                .values()
                .any(|pane| pane.open_file_text(&readme).is_some())
    });
    assert_eq!(
        app.panes[&app.focused_id()].location().unwrap().0,
        main,
        "a later fetch must not replace the marked active file"
    );
}

#[test]
fn a_remote_palette_batch_ignores_a_save_hold_when_waiting_to_restore_its_active_file() {
    let (host, mut app) = test_workspace("palette-batch-save");
    let main = open_main(&mut app);
    let readme = app.files_root().join("README.md");
    host.hold_save_replies.store(true, Ordering::SeqCst);
    host.store_started.store(false, Ordering::SeqCst);
    insert_and_save(&mut app, "// saved before marked open\n");
    wait_until(&mut app, "the save did not reach the host", |_| {
        host.store_started.load(Ordering::SeqCst)
    });
    host.hold_fetches.store(true, Ordering::SeqCst);
    host.fetch_started.store(false, Ordering::SeqCst);

    open_marked_remote_palette_files(&mut app, &["README.md", "main.rs"], "main.rs");
    wait_until(&mut app, "the README fetch did not start", |_| {
        host.fetch_started.load(Ordering::SeqCst)
    });
    assert_eq!(app.panes[&app.focused_id()].location().unwrap().0, main);

    host.hold_save_replies.store(false, Ordering::SeqCst);
    host.hold_fetches.store(false, Ordering::SeqCst);
    wait_until(&mut app, "the save and marked open did not finish", |app| {
        files_idle(app)
            && app
                .panes
                .values()
                .any(|pane| pane.open_file_text(&readme).is_some())
    });
    assert_eq!(app.panes[&app.focused_id()].location().unwrap().0, main);
}

#[test]
fn a_remote_palette_batch_orders_tabs_by_marks_when_fetches_finish_out_of_order() {
    let (host, mut app) = test_workspace("palette-batch-order");
    let root = app.files_root();
    let readme = root.join("README.md");
    let main = root.join("src/main.rs");
    *host.hold_fetch_before_read.lock().unwrap() = Some("README.md".into());

    open_marked_remote_palette_files(&mut app, &["README.md", "main.rs"], "main.rs");
    wait_until(&mut app, "main.rs did not arrive first", |_| main.is_file());
    host.hold_fetch_before_read.lock().unwrap().take();
    wait_until(&mut app, "the marked opens did not finish", |app| {
        files_idle(app)
            && app
                .panes
                .values()
                .any(|pane| pane.open_file_text(&readme).is_some())
    });

    let marked: Vec<PathBuf> = open_paths(&app)
        .into_iter()
        .filter(|path| path == &readme || path == &main)
        .collect();
    assert_eq!(marked, vec![readme, main.clone()]);
    assert_eq!(app.panes[&app.focused_id()].location().unwrap().0, main);
}

#[test]
fn a_database_in_a_remote_palette_batch_keeps_text_order_and_final_activation() {
    let (host, mut app) = test_workspace("palette-batch-database");
    make_database(&host.root.join("shop.db"));
    let root = app.files_root();
    let readme = root.join("README.md");
    let database = root.join("shop.db");
    let main = root.join("src/main.rs");
    *host.hold_fetch_before_read.lock().unwrap() = Some("README.md".into());

    open_marked_remote_palette_files(&mut app, &["README.md", "shop.db", "main.rs"], "main.rs");
    wait_until(&mut app, "main.rs did not arrive before README", |_| {
        main.is_file() && !readme.is_file()
    });
    host.hold_fetch_before_read.lock().unwrap().take();
    wait_until(&mut app, "the mixed marked opens did not finish", |app| {
        files_idle(app)
            && sql_status(app).starts_with("Connected")
            && app
                .panes
                .values()
                .any(|pane| pane.open_file_text(&readme).is_some())
    });

    let marked: Vec<PathBuf> = open_paths(&app)
        .into_iter()
        .filter(|path| path == &readme || path == &main)
        .collect();
    assert_eq!(marked, vec![readme, main.clone()]);
    assert!(app
        .panes
        .values()
        .all(|pane| pane.open_file_text(&database).is_none()));
    assert!(app.panes.values().any(|pane| {
        pane.kind() == robotou_core::PaneKind::Sql
            && pane
                .open_copy_paths()
                .iter()
                .any(|path| robotou_core::same_file(path, &database))
    }));
    assert_eq!(app.panes[&app.focused_id()].location().unwrap().0, main);
}

#[test]
fn agent_draft_image_uses_synced_copy_and_revokes_preview_on_disconnect() {
    let (host, mut app) = test_workspace("agent-image-preview");
    let bytes = robotou_server::pixels::png(&image::RgbImage::new(23, 18)).unwrap();
    let path = app.files_root().join("sample.png");
    std::fs::create_dir_all(app.files_root()).unwrap();
    std::fs::write(host.root.join("sample.png"), "unrelated host change").unwrap();
    std::fs::write(&path, &bytes).unwrap();
    assert!(app
        .add_paths_to_agent_draft(std::slice::from_ref(&path))
        .is_err());
    app.record_copy(&path, robotou_remote::Version::of(&bytes, Some(42)));
    app.add_paths_to_agent_draft(&[path]).unwrap();
    host.fetch_started.store(false, Ordering::SeqCst);
    app.execute("agent.preview_last_reference", vec![]).unwrap();
    assert!(app.inline_image.is_some());
    let mut term = Terminal::new(TestBackend::new(90, 25)).unwrap();
    term.draw(|frame| ui::render(frame, &mut app)).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while !app.poll_inline_image() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(3));
    }
    term.draw(|frame| ui::render(frame, &mut app)).unwrap();
    let shown = format!("{}", term.backend());
    assert!(
        shown.contains("23×18") || shown.contains("23x18"),
        "{shown}"
    );
    assert!(!host.fetch_started.load(Ordering::SeqCst));
    app.ssh_disconnect();
    app.poll_inline_image();
    assert!(app.inline_image.is_none());
}

#[test]
fn ssh_html_preview_reads_relative_scripts_and_images_from_its_host_directory() {
    let (host, mut app) = test_workspace("preview-html-assets");
    let dir = host.root.join("docs/architecture");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("chart.js"), b"plot()").unwrap();
    std::fs::write(dir.join("chart.png"), b"PNG").unwrap();
    std::fs::write(host.root.join("docs/other.js"), b"ignored").unwrap();
    let source = r#"<script src="chart.js"></script><img src="chart.png">
        <a href="chart.js">source</a><script src="../other.js"></script>"#;
    std::fs::write(dir.join("chart.html"), source).unwrap();
    let path = app.files_root().join("docs/architecture/chart.html");
    let reader = app.preview_window_reader(&path).unwrap();
    let linked = app.linked_reader(&path, reader, false).unwrap();
    let html = String::from_utf8(linked(65536).unwrap()).unwrap();
    assert!(html.contains("data:text/javascript;base64,cGxvdCgp"));
    assert!(html.contains("data:image/png;base64,UE5H"));
    assert!(html.contains(r#"href="chart.js""#));
    assert!(html.contains(r#"src="../other.js""#));
    assert!(!path.exists());
    app.ssh_disconnect();
    assert!(linked(65536).is_err());
}

#[test]
fn preview_window_reads_only_the_host_file_and_revokes_on_disconnect() {
    let (host, mut app) = test_workspace("window-pdf");
    std::fs::write(host.root.join("paper.pdf"), b"%PDF-sample").unwrap();
    let pdf = app.files_root().join("paper.pdf");
    let read = app.preview_window_reader(&pdf).unwrap();
    assert!(read(2).is_err());
    assert_eq!(read(64).unwrap(), b"%PDF-sample");
    assert!(!pdf.exists());
    assert!(app
        .preview_window_reader(&host.root.join("paper.pdf"))
        .is_err());
    app.ssh_disconnect();
    assert!(read(64).is_err());
}

#[test]
fn an_uncached_marked_pdf_uses_the_preview_after_its_remote_fetch() {
    let (host, mut app) = test_workspace("palette-batch-pdf");
    std::fs::write(
        host.root.join("paper.pdf"),
        b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n",
    )
    .unwrap();
    let pdf = app.files_root().join("paper.pdf");
    assert!(!pdf.exists());

    open_marked_remote_palette_files(&mut app, &["paper.pdf"], "paper.pdf");
    wait_until(&mut app, "the marked PDF fetch did not finish", |app| {
        files_idle(app) && pdf.is_file()
    });

    assert_eq!(
        app.focused_kind(),
        robotou_core::PaneKind::Editor,
        "pane kinds: {:?}; status: {}",
        app.panes
            .values()
            .map(|pane| pane.kind())
            .collect::<Vec<_>>(),
        status_line(&mut app)
    );
    assert!(pdf.is_file());
    assert!(app
        .panes
        .values()
        .all(|pane| pane.open_file_text(&pdf).is_none()));
    assert!(app.panes[&app.focused_id()]
        .open_copy_paths()
        .iter()
        .any(|path| robotou_core::same_file(path, &pdf)));
}

#[test]
fn a_remote_palette_batch_routes_text_database_and_preview_in_mark_order() {
    let (host, mut app) = test_workspace("palette-batch-mixed-kinds");
    make_database(&host.root.join("shop.db"));
    std::fs::write(host.root.join("paper.pdf"), b"%PDF-1.4\n%%EOF\n").unwrap();
    let root = app.files_root();
    let readme = root.join("README.md");
    let database = root.join("shop.db");
    let pdf = root.join("paper.pdf");

    open_marked_remote_palette_files(
        &mut app,
        &["README.md", "shop.db", "paper.pdf"],
        "paper.pdf",
    );
    wait_until(&mut app, "the mixed marked batch did not finish", |app| {
        files_idle(app)
            && sql_status(app).starts_with("Connected")
            && app.panes[&app.focused_id()].preview_selection().as_ref() == Some(&pdf)
    });

    let stack = app
        .ws
        .active_tab()
        .layout
        .stack_of(app.focused_id())
        .into_iter()
        .map(|id| app.panes[&id].kind())
        .collect::<Vec<_>>();
    assert_eq!(stack, vec![robotou_core::PaneKind::Editor]);
    // The database went to the DB box, which the preview opened after it closed.
    assert_eq!(app.modal, None);
    assert!(app.boxes[&crate::app::Launcher::Db]
        .pane_ids()
        .iter()
        .any(|id| app.panes[id].kind() == robotou_core::PaneKind::Sql));
    assert!(app
        .panes
        .values()
        .any(|pane| pane.open_file_text(&readme).is_some()));
    assert!(app.panes.values().any(|pane| {
        pane.kind() == robotou_core::PaneKind::Sql
            && pane
                .open_copy_paths()
                .iter()
                .any(|path| robotou_core::same_file(path, &database))
    }));
    assert!(app.panes[&app.focused_id()]
        .open_copy_paths()
        .iter()
        .any(|path| robotou_core::same_file(path, &pdf)));
    assert!(app.panes.values().all(
        |pane| pane.open_file_text(&database).is_none() && pane.open_file_text(&pdf).is_none()
    ));
}

#[test]
fn marked_remote_previews_keep_mark_order_with_the_selected_one_in_front() {
    let (host, mut app) = test_workspace("palette-batch-preview-order");
    std::fs::write(host.root.join("first.pdf"), b"%PDF-1.4\n%%EOF\n").unwrap();
    std::fs::write(host.root.join("second.pdf"), b"%PDF-1.4\n%%EOF\n").unwrap();
    let root = app.files_root();

    open_marked_remote_palette_files(&mut app, &["first.pdf", "second.pdf"], "first.pdf");
    wait_until(&mut app, "the marked previews did not open", |app| {
        files_idle(app)
            && app
                .panes
                .values()
                .filter(|pane| pane.kind() == robotou_core::PaneKind::Editor)
                .flat_map(|pane| pane.open_copy_paths())
                .count()
                == 2
    });

    let shown: Vec<PathBuf> = app
        .ws
        .active_tab()
        .layout
        .stack_of(app.focused_id())
        .into_iter()
        .flat_map(|id| app.panes[&id].open_copy_paths())
        .collect();
    assert_eq!(shown, [root.join("first.pdf"), root.join("second.pdf")]);
    assert_eq!(
        app.panes[&app.focused_id()].preview_selection(),
        Some(root.join("first.pdf"))
    );
    assert!(app.panes[&app.focused_id()]
        .open_copy_paths()
        .iter()
        .any(|path| robotou_core::same_file(path, &root.join("first.pdf"))));
}

#[test]
fn a_marked_file_the_editor_refuses_leaves_the_last_opened_one_in_front() {
    let (host, mut app) = test_workspace("palette-batch-refused-text");
    std::fs::write(host.root.join("paper.pdf"), b"%PDF-1.4\n%%EOF\n").unwrap();
    std::fs::write(host.root.join("large.log"), vec![b'x'; 21 * 1024 * 1024]).unwrap();
    let root = app.files_root();

    open_marked_remote_palette_files(&mut app, &["paper.pdf", "large.log"], "large.log");
    wait_until(&mut app, "the marked batch did not finish", |app| {
        files_idle(app)
    });

    // Another worker can replace the status line on the same tick. Check the
    // editor's actual refusal and the selected preview independently.
    let notices: Vec<_> = app.notices.history().map(|n| n.text.as_str()).collect();
    assert!(
        notices
            .iter()
            .any(|text| text.contains("large.log") && text.contains("larger than 20 MB")),
        "missing size refusal: {notices:?}"
    );
    assert_eq!(app.focused_kind(), robotou_core::PaneKind::Editor);
    let editor = &app.panes[&app.focused_id()];
    let selected = editor
        .preview_selection()
        .expect("PDF should stay selected");
    assert!(robotou_core::same_file(&selected, &root.join("paper.pdf")));
    assert!(editor
        .open_copy_paths()
        .iter()
        .any(|path| robotou_core::same_file(path, &selected)));
}

/// Runs one agent tool call and ticks until its answer arrives.
fn agent_call(app: &mut App, tool: &str, input: serde_json::Value) -> (bool, String) {
    if app.remote.workspace.is_some() {
        app.execute("agent.remote_on", vec![]).unwrap();
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let id = app.ws.alloc_pane_id();
    app.panes.insert(id, Box::new(Recorder(seen.clone())));
    app.run_agent_tool(1, "c1".into(), tool.into(), input);
    wait_until(app, "the agent got no answer", |_| {
        !seen.lock().unwrap().is_empty()
    });
    app.panes.remove(&id);
    let answer = seen.lock().unwrap()[0].clone();
    answer
}

#[test]
fn gate_review_an_agent_save_during_a_move_is_local_immediately_and_follows_it() {
    let (host, mut app) = test_workspace("agent-save-during-move");
    let old = open_main(&mut app);
    host.hold_moves.store(true, Ordering::SeqCst);
    start_rename(&mut app, "src", "code");
    assert!(app.remote_path_held(&old));

    let answer = agent_call(
        &mut app,
        "edit_file",
        serde_json::json!({
            "path":"src/main.rs",
            "old_text":"fn main() {}",
            "new_text":"fn edited_by_agent() {}"
        }),
    );
    let saved = std::fs::read_to_string(&old).unwrap();
    assert!(answer.0, "{answer:?}");
    assert_eq!(saved, "fn edited_by_agent() {}\n");

    host.hold_moves.store(false, Ordering::SeqCst);
    wait_until(
        &mut app,
        "the move and deferred save did not finish",
        |app| files_idle(app),
    );
    assert_eq!(host_text(&host, "code/main.rs"), saved);
}

#[test]
fn an_agents_calls_about_one_open_file_run_in_order() {
    let (host, mut app) = test_workspace("agent-order-open");
    open_main(&mut app);
    agent_calls_run_in_order(&host, &mut app);
}

#[test]
fn an_agents_calls_about_one_file_not_here_yet_run_in_order() {
    let (host, mut app) = test_workspace("agent-order-fetched");
    agent_calls_run_in_order(&host, &mut app);
}

/// Makes several calls at once, as the agent does.
fn agent_calls_run_in_order(host: &DirFiles, app: &mut App) {
    app.execute("agent.remote_on", vec![]).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let id = app.ws.alloc_pane_id();
    app.panes.insert(id, Box::new(Recorder(seen.clone())));
    let calls = [
        ("read_file", serde_json::json!({"path":"src/main.rs"})),
        (
            "write_file",
            serde_json::json!({"path":"src/main.rs","content":"one\n"}),
        ),
        (
            "edit_file",
            serde_json::json!({"path":"src/main.rs","old_text":"one","new_text":"two"}),
        ),
        ("read_file", serde_json::json!({"path":"src/main.rs"})),
    ];
    for (n, (tool, input)) in calls.into_iter().enumerate() {
        app.run_agent_tool(1, format!("c{n}"), tool.into(), input);
    }
    wait_until(app, "the agent's calls were not all answered", |app| {
        seen.lock().unwrap().len() == 4 && files_idle(app)
    });
    let seen = seen.lock().unwrap();
    assert!(seen.iter().all(|(ok, _)| *ok), "{seen:?}");
    assert!(
        seen.iter().any(|(_, text)| text.contains("two")),
        "{seen:?}"
    );
    assert_eq!(host_text(host, "src/main.rs"), "two\n");
}

#[test]
fn a_plugin_reads_and_edits_the_hosts_files_through_robotou() {
    use crate::plugin_tests::{ask, fake_plugins, wait_status};
    let host = new_host("plugin");
    let local = scratch("local-p");
    std::fs::write(local.join("README.md"), "the local readme").unwrap();
    let mut app = remote_workspace_app(&local, &scratch("cache-p"));
    let home = scratch("plugin-home");
    let plugins = fake_plugins(&home, "works", "");
    let manifest = home.join("config/plugins/works/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap().replace(
        "[\"read-files\"]",
        "[\"read-files\", \"write-files\", \"run\"]",
    );
    std::fs::write(&manifest, text).unwrap();
    drop(plugins);
    app.load_plugins(fake_plugins_reloaded(&home));
    app.execute("plugins.enable", vec!["works".into()]).unwrap();
    app.answer_confirm(true);

    // The host's file, never the local project's; paths are the workspace's.
    ask(
        &mut app,
        "works",
        "files/read",
        serde_json::json!({"path": "README.md"}),
    );
    wait_status(&mut app, "remote readme");
    ask(
        &mut app,
        "works",
        "files/list",
        serde_json::json!({"dir": "src"}),
    );
    wait_status(
        &mut app,
        &serde_json::json!({"entries": ["main.rs"]}).to_string(),
    );
    ask(
        &mut app,
        "works",
        "editor/edit",
        serde_json::json!({"path": "src/main.rs", "old": "fn main() {}", "new": "fn main() { go() }"}),
    );
    wait_until(&mut app, "the plugin's edit never reached the host", |_| {
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap() == "fn main() { go() }\n"
    });
    // The save is said in the status line too, and would hide the next answer there.
    settle_files(&mut app);
    // Programs run on the host, through its server; this host has none.
    ask(
        &mut app,
        "works",
        "process/run",
        serde_json::json!({"command": "ls"}),
    );
    wait_status(&mut app, "\"ok\":false");
    app.plugins.stop_all();
}

/// The fake plugin's config under `home` as it is now (after its plugin.toml was changed).
fn fake_plugins_reloaded(home: &std::path::Path) -> crate::plugins::Plugins {
    crate::plugins::Plugins::at(
        &home.join("config"),
        &home.join("data"),
        "[plugins.works]\nwho = \"Ada\"\n",
    )
}

#[cfg(unix)]
#[test]
fn the_agent_does_not_follow_the_hosts_links_out_of_the_workspace() {
    let host = new_host("links");
    let outside = scratch("links-outside");
    std::fs::write(outside.join("secret"), "top secret").unwrap();
    std::os::unix::fs::symlink(&outside, host.root.join("out")).unwrap();
    let mut app = remote_workspace_app(&scratch("local-links"), &scratch("cache-links"));
    for (tool, input) in [
        ("read_file", serde_json::json!({"path": "out/secret"})),
        ("open_in_editor", serde_json::json!({"path": "out/secret"})),
        ("list_dir", serde_json::json!({"path": "out"})),
        (
            "write_file",
            serde_json::json!({"path": "out/new", "content": "x"}),
        ),
    ] {
        let (ok, text) = agent_call(&mut app, tool, input);
        assert!(
            !ok && text.contains("outside the project"),
            "{tool}: {text}"
        );
    }
    assert!(!outside.join("new").exists());
    assert!(host.fetches.lock().unwrap().is_empty(), "nothing was read");
}

#[test]
fn the_agent_reads_and_edits_files_on_the_host() {
    let host = new_host("agent");
    let local = scratch("local-d");
    std::fs::write(local.join("README.md"), "the local readme").unwrap();
    let mut app = remote_workspace_app(&local, &scratch("cache-d"));

    // Reading fetches the host's file, never the local project's.
    let (ok, text) = agent_call(
        &mut app,
        "read_file",
        serde_json::json!({"path": "README.md"}),
    );
    assert!(ok, "{text}");
    assert!(
        text.contains("remote readme") && !text.contains("local readme"),
        "{text}"
    );

    // An edit (of a file not read yet) reaches the host; the answer waits for the host's.
    let (ok, text) = agent_call(
        &mut app,
        "edit_file",
        serde_json::json!({"path": "src/main.rs", "old_text": "fn main() {}", "new_text": "fn main() { run() }"}),
    );
    assert!(ok, "{text}");
    assert!(text.contains("saved on the host"), "{text}");
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "fn main() { run() }\n"
    );

    // A change on the host meanwhile: the agent's next edit is not saved there.
    std::fs::write(host.root.join("src/main.rs"), "fn theirs() {}\n").unwrap();
    let (ok, text) = agent_call(
        &mut app,
        "edit_file",
        serde_json::json!({"path": "src/main.rs", "old_text": "run()", "new_text": "go()"}),
    );
    assert!(!ok && text.contains("NOT saved to the host"), "{text}");
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "fn theirs() {}\n"
    );

    // A new file is created on the host, never over an existing one.
    let (ok, text) = agent_call(
        &mut app,
        "write_file",
        serde_json::json!({"path": "src/new.rs", "content": "pub fn new() {}\n"}),
    );
    assert!(ok, "{text}");
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/new.rs")).unwrap(),
        "pub fn new() {}\n"
    );

    // Listing is the host's; the local project is untouched.
    let (ok, text) = agent_call(&mut app, "list_dir", serde_json::json!({"path": "."}));
    assert!(
        ok && text.contains("src/") && text.contains("README.md"),
        "{text}"
    );
    assert!(!local.join("src").exists());
    // Diagnostics are the language servers' (on the host) for the workspace's files, not those
    // a local project reported before.
    let problem = |message: &str| robotou_core::Diagnostic {
        range: robotou_core::LspRange::new(
            robotou_core::LspPos::new(0, 0),
            robotou_core::LspPos::new(0, 1),
        ),
        severity: robotou_core::Severity::Error,
        message: message.into(),
        source: None,
        code: None,
    };
    let cache_root = app.files_root();
    app.problems
        .insert(cache_root.join("src/lib.rs"), vec![problem("on-the-host")]);
    app.problems.insert(
        local.join("old.rs"),
        vec![problem("from-the-local-project")],
    );
    let (ok, text) = agent_call(&mut app, "get_diagnostics", serde_json::json!({}));
    assert!(ok, "{text}");
    assert_eq!(text, "src/lib.rs:1:1: error: on-the-host");
    let (ok, text) = agent_call(
        &mut app,
        "get_diagnostics",
        serde_json::json!({"path": "src/new.rs"}),
    );
    assert!(ok && text == "no problems", "{text}");
    // Paths out of the project are refused as locally.
    let (ok, text) = agent_call(&mut app, "read_file", serde_json::json!({"path": "../x"}));
    assert!(!ok && text.contains("outside the project"), "{text}");
}

mod ssh_review {
    use super::*;
    use crate::agent_tests::{result_text, tool_reply, wait_for_text, wait_idle};
    use robotou_agent::testing::{Fake, Reply};
    use serde_json::{json, Value};

    fn setup(name: &str) -> (Arc<DirFiles>, App, Fake) {
        let (host, app) = test_workspace(name);
        with_agent(host, app)
    }

    fn with_agent(host: Arc<DirFiles>, mut app: App) -> (Arc<DirFiles>, App, Fake) {
        let fake = Fake::new();
        app.panes.insert(
            app.docks.agent,
            Box::new(robotou_agent::AgentPane::with_factory(fake.factory(&[]))),
        );
        app.run_agent_command(
            "agent.remote_mode",
            vec!["dev:/home/deb/p".into(), "unix".into()],
        )
        .unwrap();
        (host, app, fake)
    }

    fn ask(app: &mut App, fake: &Fake, calls: Vec<(&str, &str, Value)>) {
        fake.push(tool_reply(calls));
        fake.push(Reply::text(&["finished"]));
        app.execute("agent.remote_on", vec![]).unwrap();
        app.execute("agent.ask", vec!["change".into()]).unwrap();
    }

    fn edit() -> (&'static str, &'static str, Value) {
        (
            "one",
            "edit_file",
            json!({"path":"README.md","old_text":"remote readme","new_text":"new title"}),
        )
    }

    fn create() -> (&'static str, &'static str, Value) {
        (
            "two",
            "write_file",
            json!({"path":"new.txt","content":"new file"}),
        )
    }

    #[cfg(unix)]
    #[test]
    fn revoking_access_during_ssh_review_stops_the_approved_edit_even_after_reenable() {
        let (host, mut app, fake) = setup("revoke-ssh-edit");
        ask(&mut app, &fake, vec![edit()]);
        wait_for_text(&mut app, "[Approve]");
        host.fetch_started.store(false, Ordering::SeqCst);
        host.hold_fetches.store(true, Ordering::SeqCst);
        press(&mut app, KeyCode::Enter);
        wait_until(&mut app, "approval did not recheck host", |_| {
            host.fetch_started.load(Ordering::SeqCst)
        });
        app.execute("agent.remote_off", vec![]).unwrap();
        app.execute("agent.remote_on", vec![]).unwrap();
        host.hold_fetches.store(false, Ordering::SeqCst);
        wait_until(&mut app, "missing refusal", |_| fake.requests().len() == 2);
        wait_idle(&mut app);
        let results = result_text(&fake, 1);
        assert!(
            results[0].0 && results[0].1.contains("revoked"),
            "{results:?}"
        );
        assert_eq!(host.stores.load(Ordering::SeqCst), 0);
        assert!(!app.files_root().join("README.md").exists());
        assert_eq!(host_text(&host, "README.md"), "remote readme\n");
    }

    #[test]
    fn closing_chat_during_read_discards_ssh_bytes_before_caching() {
        let (host, mut app, fake) = setup("revoke-ssh-read");
        host.hold_fetches.store(true, Ordering::SeqCst);
        ask(
            &mut app,
            &fake,
            vec![("read", "read_file", json!({"path":"README.md"}))],
        );
        wait_until(&mut app, "no read", |_| {
            host.fetch_started.load(Ordering::SeqCst)
        });
        app.execute("subtab.close", vec![]).unwrap();
        host.hold_fetches.store(false, Ordering::SeqCst);
        wait_until(&mut app, "read not released", |app| files_idle(app));
        assert!(!app.files_root().join("README.md").exists());
        assert_eq!(fake.requests().len(), 1);
    }

    #[test]
    fn file_review_rejects_a_different_ssh_link_even_at_the_same_generation() {
        let (host, mut app, fake) = setup("review-replace");
        let (_server, first) = crate::agent_remote::server_for_tests();
        let (_other, second) = crate::agent_remote::server_for_tests();
        first.client().unwrap();
        second.client().unwrap();
        assert_eq!(first.generation(), second.generation());
        *host.link.lock().unwrap() = Some(first);
        ask(&mut app, &fake, vec![edit()]);
        wait_for_text(&mut app, "[Approve]");
        *host.link.lock().unwrap() = Some(second);
        press(&mut app, KeyCode::Enter);
        wait_until(&mut app, "review result", |_| fake.requests().len() == 2);
        wait_idle(&mut app);
        let results = result_text(&fake, 1);
        assert!(
            results[0].0 && results[0].1.contains("fresh review"),
            "{results:?}"
        );
        assert_eq!(host.stores.load(Ordering::SeqCst), 0);
        assert!(!app.files_root().join("README.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn replacing_the_link_while_fetching_cannot_produce_an_approval() {
        let (host, mut app, fake) = setup("review-fetch-replace");
        let (_server, first) = crate::agent_remote::server_for_tests();
        let (_other, second) = crate::agent_remote::server_for_tests();
        first.client().unwrap();
        second.client().unwrap();
        *host.link.lock().unwrap() = Some(first);
        host.hold_fetches.store(true, Ordering::SeqCst);
        ask(&mut app, &fake, vec![edit()]);
        wait_until(&mut app, "no review read", |_| {
            host.fetch_started.load(Ordering::SeqCst)
        });
        *host.link.lock().unwrap() = Some(second);
        host.hold_fetches.store(false, Ordering::SeqCst);
        let shown = wait_for_text(&mut app, "SSH review unavailable");
        assert!(!shown.contains("[Approve"), "{shown}");
        assert_eq!(host.stores.load(Ordering::SeqCst), 0);
        assert!(!app.files_root().join("README.md").exists());
    }

    #[test]
    fn global_agent_requires_this_chat_to_choose_the_ssh_session_and_can_retry() {
        let data = tempfile::tempdir().unwrap();
        let _guard = crate::workspaces::test_data_dir(data.path());
        let (host, mut app, fake) = setup("global-agent");
        app.session_name = "dev-session".into();
        let mut desk = crate::desk::Desk::default();
        desk.start_agent(&mut app).unwrap();
        let id = app.agent_pane().unwrap().shell_chat();
        assert!(app.denied_remote_tool(id, "read", "read_file"));
        assert!(!app.needs_folder_for(id));
        app.execute("agent.workspace", vec!["dev-session".into()])
            .unwrap();
        assert!(!app.denied_remote_tool(id, "read", "read_file"));
        fake.push(tool_reply(vec![(
            "run",
            "run_command",
            json!({"command":"pwd"}),
        )]));
        fake.push(Reply::text(&["finished"]));
        app.execute("agent.ask", vec!["check".into()]).unwrap();
        let card = wait_for_text(&mut app, "[Retry review]");
        assert!(!card.contains("[Run once]"));
        let (_server, link) = crate::agent_remote::server_for_tests();
        link.client().unwrap();
        *host.link.lock().unwrap() = Some(link);
        press(&mut app, KeyCode::Enter);
        let card = wait_for_text(&mut app, "[Run once]");
        assert!(card.contains("dev-session") && card.contains("SSH ·"));
        assert_eq!(fake.requests().len(), 1);
        app.execute("agent.remote_off", vec![]).unwrap();
        assert!(app.denied_remote_tool(id, "run", "run_command"));
        assert!(app.denied_remote_tool(id, "read", "read_file"));
        press(&mut app, KeyCode::Enter);
        assert_eq!(fake.requests().len(), 1);
        press(&mut app, KeyCode::Esc);
        wait_idle(&mut app);
        assert!(!app.needs_folder_for(id));
    }

    #[test]
    fn agent_target_selection_keeps_files_on_the_workspace() {
        let (_host, mut app, _) = setup("agent-target");
        let cache = app.files_root();
        assert!(!app.agent_needs_local_folder());
        assert!(app
            .execute("agent.local", vec![cache.display().to_string()])
            .is_err());
        assert!(!app.agent_needs_local_folder());
        let local = scratch("agent-local");
        app.execute("agent.local", vec![local.display().to_string()])
            .unwrap();
        assert_eq!(
            app.agent_commands.folder,
            Some(local.canonicalize().unwrap())
        );
        assert_eq!(app.files_root(), cache);
        app.execute("agent.workspace", vec![]).unwrap();
        assert!(app.agent_commands.workspace);
        assert!(app.agent_command_place(0).is_err());
        app.execute("agent.local", vec![]).unwrap();
        assert!(!app.agent_commands.workspace);
        assert!(!app.agent_needs_local_folder());
        assert_eq!(app.files_root(), cache);
        app.agent_commands.folder = Some(local.join("no-longer-present"));
        assert!(app.agent_needs_local_folder());
        assert!(matches!(
            app.command_review(0, &json!({"command":"pwd"})).1,
            Some(robotou_core::pane::AgentFileReview::ChooseLocalFolder)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn agent_commands_default_to_local_and_allow_explicit_override() {
        let (host, mut app, fake) = setup("local-command");
        let (_server, link) = crate::agent_remote::server_for_tests();
        app.local_link = Some(link);
        let folder = scratch("agent-shell").join("folder with spaces");
        std::fs::create_dir(&folder).unwrap();
        let input = json!({"command":"pwd; printf done > result"});
        assert!(!app.agent_needs_local_folder());
        let (_, target, root) = app.shell_scope(0).unwrap();
        assert_eq!(target, "Local");
        assert_eq!(
            std::path::PathBuf::from(root).canonicalize().unwrap(),
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
        fake.push(tool_reply(vec![("run", "run_command", input.clone())]));
        fake.push(Reply::text(&["finished"]));
        app.execute("agent.ask", vec!["local command".into()])
            .unwrap();
        let card = wait_for_text(&mut app, "[Run once]");
        assert!(card.contains("Local"));
        assert!(matches!(app.mode, crate::modes::Mode::Normal));
        assert_eq!(fake.requests().len(), 1);
        assert!(!app.shell_pane().unwrap().remote_access());
        assert!(app
            .execute("agent.local", vec![app.files_root().display().to_string()])
            .is_err());
        app.open_palette(&format!(">agent local {}/", folder.display()));
        wait_until(
            &mut app,
            "local folders did not load",
            |app| matches!(&app.mode,crate::modes::Mode::Palette(state) if state.folder_choice && !state.loading && state.picker.as_ref().is_some_and(|picker| !picker.remote && picker.folders_only)),
        );
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        let card = wait_for_text(&mut app, "[Run once]");
        assert!(
            card.contains("Local") && card.contains("$SHELL -c"),
            "{card}"
        );
        assert!(!folder.join("result").exists());
        press(&mut app, KeyCode::Enter);
        wait_until(&mut app, "approved command did not reply", |_| {
            fake.requests().len() >= 2
        });
        let answers = result_text(&fake, 1);
        assert!(
            !answers[0].0 && answers[0].1.contains("folder with spaces"),
            "{answers:?}"
        );
        assert_eq!(
            std::fs::read_to_string(folder.join("result")).unwrap(),
            "done"
        );
        assert!(!host.root.join("result").exists());
        assert!(app.remote.workspace.is_some());
        assert!(app.command_place().is_none());
        let (_, prior) = app.command_review(0, &input);
        app.execute("agent.workspace", vec![]).unwrap();
        assert!(
            app.agent_command_place(0).is_err(),
            "disconnected SSH must not fall back"
        );
        app.execute("agent.local", vec![]).unwrap();
        assert!(app.agent_command_place(0).is_ok());
        assert_ne!(prior, app.command_review(0, &input).1);
    }

    #[cfg(unix)]
    #[test]
    fn command_review_rejects_a_different_ssh_link_even_at_the_same_generation() {
        let (host, mut app, fake) = setup("command-review");
        app.execute("agent.workspace", vec![]).unwrap();
        let (_server, first) = crate::agent_remote::server_for_tests();
        let (_other, second) = crate::agent_remote::server_for_tests();
        first.client().unwrap();
        second.client().unwrap();
        assert_eq!(first.generation(), second.generation());
        *host.link.lock().unwrap() = Some(first);
        ask(
            &mut app,
            &fake,
            vec![("run", "run_command", json!({"command":"pwd"}))],
        );
        let card = wait_for_text(&mut app, "[Run once]");
        assert!(
            card.contains("SSH ·") && card.contains("$SHELL -lc"),
            "{card}"
        );
        *host.link.lock().unwrap() = Some(second);
        press(&mut app, KeyCode::Enter);
        wait_idle(&mut app);
        let results = result_text(&fake, 1);
        assert!(
            results[0].0 && results[0].1.contains("fresh review"),
            "{results:?}"
        );
    }

    #[test]
    fn full_access_waits_for_the_selected_ssh_host_to_finish_review() {
        let data = tempfile::tempdir().unwrap();
        let _guard = crate::workspaces::test_data_dir(data.path());
        let (host, mut app, fake) = setup("full-ssh");
        app.session_name = "dev-session".into();
        let mut desk = crate::desk::Desk::default();
        desk.start_agent(&mut app).unwrap();
        let (_server, link) = crate::agent_remote::server_for_tests();
        link.client().unwrap();
        *host.link.lock().unwrap() = Some(link);
        app.execute("agent.workspace", vec!["dev-session".into()])
            .unwrap();
        app.execute("agent.full", vec![]).unwrap();
        app.answer_confirm(true);
        host.hold_fetches.store(true, Ordering::SeqCst);
        fake.push(tool_reply(vec![edit()]));
        fake.push(Reply::text(&["changed"]));
        app.execute("agent.ask", vec!["change".into()]).unwrap();
        wait_until(&mut app, "no review read", |_| {
            host.fetch_started.load(Ordering::SeqCst)
        });
        assert_eq!(host.stores.load(Ordering::SeqCst), 0);
        host.hold_fetches.store(false, Ordering::SeqCst);
        wait_until(&mut app, "full access did not finish", |app| {
            files_idle(app) && fake.requests().len() == 2
        });
        assert_eq!(host.stores.load(Ordering::SeqCst), 1);
        assert!(std::fs::read_to_string(host.root.join("README.md"))
            .unwrap()
            .contains("new title"));
    }

    #[test]
    fn pending_and_rejected_reads_never_write_or_publish_a_cache_file() {
        let (host, mut app, fake) = setup("pending-review");
        host.hold_fetches.store(true, Ordering::SeqCst);
        ask(&mut app, &fake, vec![edit()]);
        wait_until(&mut app, "no review read", |_| {
            host.fetch_started.load(Ordering::SeqCst)
        });
        let shown = screen_text_sized(&mut app, 150, 35);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Esc);
        host.hold_fetches.store(false, Ordering::SeqCst);
        assert!(
            shown.contains("Reading the SSH") && !shown.contains("[Approve"),
            "{shown}"
        );
        wait_until(&mut app, "cancelled read", |app| {
            files_idle(app) && fake.requests().len() == 2
        });
        assert!(result_text(&fake, 1)[0].0);
        assert_eq!(host.stores.load(Ordering::SeqCst), 0);
        assert!(!app.files_root().join("README.md").exists());
    }

    #[test]
    fn independent_files_recheck_host_and_create_only_after_confirmation() {
        let (host, mut app, fake) = setup("review-batch");
        ask(
            &mut app,
            &fake,
            vec![
                edit(),
                create(),
                (
                    "three",
                    "write_file",
                    json!({"path":"skip.txt","content":"omitted"}),
                ),
            ],
        );
        let shown = wait_for_text(&mut app, "Review choices");
        assert!(
            shown.contains("-remote readme") && shown.contains("+new title"),
            "{shown}"
        );
        assert!(!app.files_root().join("README.md").exists());
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        assert!(screen_text_sized(&mut app, 150, 38).contains("New SSH file"));
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Enter);
        assert!(screen_text_sized(&mut app, 150, 38).contains("SSH · dev:"));
        std::fs::write(host.root.join("README.md"), "manual readme\n").unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        wait_until(&mut app, "batch results", |_| fake.requests().len() == 2);
        let results = result_text(&fake, 1);
        assert_eq!(
            results.iter().map(|r| r.0).collect::<Vec<_>>(),
            [true, false, true],
            "{results:?}"
        );
        assert_eq!(
            std::fs::read_to_string(host.root.join("README.md")).unwrap(),
            "manual readme\n"
        );
        assert_eq!(
            std::fs::read_to_string(host.root.join("new.txt")).unwrap(),
            "new file"
        );
        assert!(!host.root.join("skip.txt").exists());
        assert_eq!(host.stores.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn new_path_race_and_reconnection_expire_the_approval() {
        for reconnect in [false, true] {
            if reconnect && !cfg!(target_os = "linux") {
                continue;
            }
            let (host, mut app, fake) = setup("review-create");
            ask(&mut app, &fake, vec![create()]);
            wait_for_text(&mut app, "New SSH file");
            if reconnect {
                let generation = app.remote.connection.as_ref().unwrap().generation();
                #[cfg(target_os = "linux")]
                app.remote.connection.as_mut().unwrap().redial();
                settle_connection_at(&mut app, Instant::now());
                assert!(app.remote.connection.as_ref().unwrap().generation() > generation);
                app.tick();
            } else {
                std::fs::write(host.root.join("new.txt"), "manual").unwrap();
            }
            press(&mut app, KeyCode::Enter);
            wait_until(&mut app, "new file race", |_| fake.requests().len() == 2);
            assert!(
                result_text(&fake, 1)[0].0,
                "reconnect={reconnect}, {:?}",
                result_text(&fake, 1)
            );
            assert!(!app.files_root().join("new.txt").exists());
            assert_eq!(host.stores.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn ssh_file_write_is_single_use_and_checks_the_live_buffer() {
        for dirty in [false, true] {
            let (host, mut app, fake) = setup("review-buffer");
            let path = app.files_root().join("README.md");
            if dirty {
                app.open_file(path.clone());
                wait_until(&mut app, "initial open", |app| {
                    files_idle(app) && app.current_text(&path).is_some()
                });
            }
            ask(&mut app, &fake, vec![edit()]);
            let shown = wait_for_text(&mut app, "[Approve]");
            assert!(!shown.contains("Approve all"));
            press(&mut app, KeyCode::Char('a'));
            if dirty {
                app.open_file(path.clone());
                press(&mut app, KeyCode::Char('x'));
                app.focus = crate::app::Focus::Dock(crate::app::DockKind::Agent);
            }
            press(&mut app, KeyCode::Enter);
            wait_until(&mut app, "review result", |_| fake.requests().len() == 2);
            wait_idle(&mut app);
            assert_eq!(result_text(&fake, 1)[0].0, dirty);
            assert_eq!(
                std::fs::read_to_string(host.root.join("README.md")).unwrap(),
                if dirty {
                    "remote readme\n"
                } else {
                    "new title\n"
                }
            );
            if dirty {
                assert!(app.current_text(&path).unwrap().contains('x'));
            }
        }
    }

    fn history_edit(name: &str) -> (Arc<DirFiles>, App, Fake) {
        apply_history_edit(setup(name))
    }

    fn apply_history_edit(
        (host, mut app, fake): (Arc<DirFiles>, App, Fake),
    ) -> (Arc<DirFiles>, App, Fake) {
        ask(&mut app, &fake, vec![edit()]);
        wait_for_text(&mut app, "[Approve]");
        press(&mut app, KeyCode::Enter);
        wait_until(&mut app, "saved on host", |_| fake.requests().len() == 2);
        wait_idle(&mut app);
        (host, app, fake)
    }

    fn review_history(app: &mut App) {
        app.run_cmdline("agent history");
        let shown = screen_text_sized(app, 150, 38);
        assert!(
            shown.contains("SSH file changes") && shown.contains("README.md"),
            "{shown}"
        );
        press(app, KeyCode::Char(' '));
        press(app, KeyCode::Enter);
        let shown = screen_text_sized(app, 150, 38);
        assert!(
            shown.contains("Confirm decisions") && shown.contains("SSH · dev:"),
            "{shown}"
        );
    }

    fn confirm_history(app: &mut App) {
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    }

    #[test]
    fn ssh_history_undo_redo_waits_for_receipts_without_model_calls() {
        let (host, mut app, fake) = history_edit("history-ssh");
        review_history(&mut app);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        assert_eq!(host.stores.load(Ordering::SeqCst), 1);
        for (index, text, label) in [
            (2, "remote readme\n", "Undone"),
            (3, "new title\n", "Reapplied"),
        ] {
            review_history(&mut app);
            host.hold_save_replies.store(true, Ordering::SeqCst);
            confirm_history(&mut app);
            wait_until(&mut app, "history upload", |_| {
                host.stores.load(Ordering::SeqCst) == index
            });
            let early = screen_text_sized(&mut app, 150, 38);
            host.hold_save_replies.store(false, Ordering::SeqCst);
            assert!(!early.contains(label), "{early}");
            wait_for_text(&mut app, label);
            assert_eq!(
                std::fs::read_to_string(host.root.join("README.md")).unwrap(),
                text
            );
            assert_eq!(fake.requests().len(), 2);
        }
    }

    #[test]
    fn ssh_history_restores_through_the_configured_cache_name() {
        let host = new_host("history-alias");
        let cache = cache_with_another_resolved_name("history-alias");
        let app = remote_workspace_app(&scratch("history-alias-local"), &cache);
        let (host, mut app, fake) = apply_history_edit(with_agent(host, app));
        assert_eq!(host_text(&host, "README.md"), "new title\n");
        review_history(&mut app);
        confirm_history(&mut app);
        wait_for_text(&mut app, "Undone");
        assert_eq!(host_text(&host, "README.md"), "remote readme\n");
        assert_eq!(fake.requests().len(), 2);
    }

    #[test]
    fn ssh_history_conflict_after_fetch_never_reports_a_successful_undo() {
        let (host, mut app, fake) = history_edit("history-store-race");
        review_history(&mut app);
        host.store_started.store(false, Ordering::SeqCst);
        host.hold_saves.store(true, Ordering::SeqCst);
        confirm_history(&mut app);
        wait_until(&mut app, "checked upload", |_| {
            host.store_started.load(Ordering::SeqCst)
        });
        std::fs::write(host.root.join("README.md"), "concurrent").unwrap();
        host.hold_saves.store(false, Ordering::SeqCst);
        wait_until(&mut app, "conflicted upload", |app| files_idle(app));
        assert_eq!(
            std::fs::read_to_string(host.root.join("README.md")).unwrap(),
            "concurrent"
        );
        assert_eq!(fake.requests().len(), 2);
        review_history(&mut app);
        let shown = screen_text_sized(&mut app, 150, 38);
        assert!(shown.contains("Undo 1 · Redo 0"), "{shown}");
    }

    #[cfg(unix)]
    #[test]
    fn ssh_history_rechecks_the_link_after_a_delayed_fetch() {
        let (host, mut app, fake) = history_edit("history-reconnect");
        review_history(&mut app);
        host.fetch_started.store(false, Ordering::SeqCst);
        host.hold_fetches.store(true, Ordering::SeqCst);
        confirm_history(&mut app);
        wait_until(&mut app, "pending undo", |_| {
            host.fetch_started.load(Ordering::SeqCst)
        });
        let (_server, replacement) = crate::agent_remote::server_for_tests();
        *host.link.lock().unwrap() = Some(replacement);
        host.hold_fetches.store(false, Ordering::SeqCst);
        wait_until(&mut app, "stale restore", |app| files_idle(app));
        assert_eq!(host.stores.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read_to_string(host.root.join("README.md")).unwrap(),
            "new title\n"
        );
        assert_eq!(fake.requests().len(), 2);
    }

    #[test]
    fn ssh_history_leaves_concurrent_changes_and_offline_copies_alone() {
        for offline in [true, false] {
            let (host, mut app, fake) = history_edit("history-race");
            review_history(&mut app);
            host.offline.store(offline, Ordering::SeqCst);
            if !offline {
                std::fs::write(host.root.join("README.md"), "another edit").unwrap();
            }
            confirm_history(&mut app);
            wait_until(&mut app, "history recheck", |app| files_idle(app));
            assert_eq!(host.stores.load(Ordering::SeqCst), 1);
            assert_eq!(
                std::fs::read_to_string(app.files_root().join("README.md")).unwrap(),
                "new title\n"
            );
            assert_eq!(fake.requests().len(), 2);
        }
    }

    #[test]
    fn offline_does_not_grant_a_write() {
        let (host, mut app, fake) = setup("review-offline");
        host.offline.store(true, Ordering::SeqCst);
        ask(&mut app, &fake, vec![edit()]);
        let shown = wait_for_text(&mut app, "SSH review unavailable");
        assert!(!shown.contains("[Approve"));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        wait_until(&mut app, "rejection", |_| fake.requests().len() == 2);
        assert_eq!(host.stores.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn ssh_review_never_authorizes_using_only_the_local_cache() {
    let (_, mut app) = test_workspace("preview");
    let input = serde_json::json!({"path": "README.md", "content": "x"});
    for cached in [false, true] {
        if cached {
            assert!(
                agent_call(
                    &mut app,
                    "read_file",
                    serde_json::json!({"path": "README.md"})
                )
                .0
            );
        }
        let (_, review) = app.agent_preview("write_file", &input);
        assert!(matches!(
            review,
            Some(robotou_core::pane::AgentFileReview::Unavailable(_))
        ));
    }
}

#[test]
fn disconnecting_closes_the_remote_workspace() {
    new_host("disconnect");
    let local = scratch("local-e");
    let cache = scratch("cache-e");
    let mut app = remote_workspace_app(&local, &cache);
    app.execute("ssh.disconnect", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none());
    assert_eq!(app.files_root(), local);
}

/// Records the agent tool answers it is sent.
struct Recorder(Arc<Mutex<Vec<(bool, String)>>>);

impl robotou_core::Pane for Recorder {
    fn kind(&self) -> robotou_core::PaneKind {
        robotou_core::PaneKind::Agent
    }
    fn title(&self) -> String {
        "recorder".into()
    }
    fn render(
        &mut self,
        _: ratatui::layout::Rect,
        _: &mut ratatui::buffer::Buffer,
        _: bool,
        _: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
    }
    fn handle_event(&mut self, ev: &robotou_core::PaneEvent, _: &mut robotou_core::Ctx) {
        if let robotou_core::PaneEvent::AgentToolResult { ok, content, .. } = ev {
            self.0.lock().unwrap().push((*ok, content.clone()));
        }
    }
}

/// The status bar (the last row), the input row above it with the key hints, and the
/// background of the mode badge's first cell.
fn bottom_rows(app: &mut App) -> (String, String, ratatui::style::Color) {
    let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
    terminal.draw(|frame| ui::render(frame, app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let row = |y: u16| -> String {
        (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol().to_string())
            .collect()
    };
    let status = buffer.area.height - 2;
    (row(status), row(status - 1), buffer[(1, status)].bg)
}

#[test]
fn the_status_bar_names_the_mode_and_the_input_row_shows_its_keys() {
    use ratatui::style::Color;
    let (mut app, _) = app_with(probe_ok());
    let (status, hints, bg) = bottom_rows(&mut app);
    // No mode badge while working: the status row starts with the place.
    assert!(status.starts_with(" ⌂ local "), "{status}");
    assert!(
        hints.contains("search") && hints.contains("all actions"),
        "{hints}"
    );
    assert_eq!(bg, Color::Gray);

    app.execute("remote.open", Vec::new()).unwrap();
    let (status, hints, bg) = bottom_rows(&mut app);
    assert!(status.starts_with(" PICK HOST "), "{status}");
    assert!(
        hints
            .trim_start()
            .starts_with("Enter choose its folder  ↑↓ choose  type filter"),
        "{hints}"
    );
    assert!(hints.contains("Esc close"), "{hints}");
    assert_eq!(bg, Color::Yellow);
    press(&mut app, KeyCode::Esc);

    app.execute("ssh.connect", Vec::new()).unwrap();
    let (status, hints, _) = bottom_rows(&mut app);
    assert!(status.starts_with(" PICK HOST ") && hints.trim_start().starts_with("Enter connect"));
    press(&mut app, KeyCode::Esc);

    app.execute("goto.file", Vec::new()).unwrap();
    let (status, hints, _) = bottom_rows(&mut app);
    assert!(status.starts_with(" PALETTE ") && hints.trim_start().starts_with("Enter run"));
    press(&mut app, KeyCode::Esc);
    assert!(
        bottom_rows(&mut app).0.starts_with(" ⌂ local "),
        "back to work"
    );
}

#[test]
fn remote_terminal_opens_on_the_host_and_closes_with_the_workspace() {
    let host = new_host("terminal");
    *host.link.lock().unwrap() = Some(unreachable_link());
    let mut app = remote_workspace_app(&scratch("local-t"), &scratch("cache-t"));
    let terminal = app.docks.terminal;
    app.execute("remote.terminal", Vec::new()).unwrap();
    assert!(
        app.panes[&terminal]
            .recent_output_in("dev (remote)", 1)
            .is_some(),
        "no remote terminal session"
    );
    assert_eq!(
        app.focus,
        crate::app::Focus::Dock(crate::app::DockKind::Terminal),
        "the terminal panel is shown"
    );
    // Asking again switches to it rather than opening a second one.
    app.execute("remote.terminal", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.panes[&terminal]
        .recent_output_in("dev (remote)", 1)
        .is_none());
}

#[test]
fn in_a_remote_workspace_the_terminal_panel_is_on_the_host_and_closes() {
    let host = new_host("follow");
    *host.link.lock().unwrap() = Some(unreachable_link());
    let mut app = remote_workspace_app(&scratch("local-follow"), &scratch("cache-follow"));
    let terminal = app.docks.terminal;
    let has = |app: &App, name: &str| app.panes[&terminal].recent_output_in(name, 1).is_some();
    // Showing the panel opens a terminal on the host, not a local shell.
    app.execute("panel.toggle_terminal", Vec::new()).unwrap();
    status_line(&mut app);
    app.tick();
    assert!(
        has(&app, "dev (remote)"),
        "the panel did not follow the host"
    );
    assert_eq!(app.panes[&terminal].sub_tab_count(), 1, "no local shell");
    // A new sub-tab is another terminal on the host.
    app.execute("subtab.new", Vec::new()).unwrap();
    app.tick();
    assert!(has(&app, "dev (remote) 2"));
    // Split commands keep both new shells on the same remote host.
    for (id, name) in [
        ("pane.split_right", "dev (remote) 3"),
        ("pane.split_down", "dev (remote) 4"),
    ] {
        app.execute(id, Vec::new()).unwrap();
        app.tick();
        assert!(has(&app, name));
    }
    assert_eq!(app.panes[&terminal].sub_tab_count(), 4);
    app.execute("subtab.close", Vec::new()).unwrap();
    app.execute("subtab.close", Vec::new()).unwrap();
    // Closing every sub-tab hides the panel instead of starting a local shell.
    app.execute("subtab.close", Vec::new()).unwrap();
    app.execute("subtab.close", Vec::new()).unwrap();
    app.tick();
    assert_eq!(app.panes[&terminal].sub_tab_count(), 0);
    assert!(!crate::app::DockKind::Terminal.visible(app.ws.active_tab()));
    // Shown again, it reattaches on the host.
    app.execute("panel.toggle_terminal", Vec::new()).unwrap();
    status_line(&mut app);
    app.tick();
    assert!(has(&app, "dev (remote)"));
    // Back to the local project: new sub-tabs are local shells again.
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(!has(&app, "dev (remote)"));
    app.execute("term.new", Vec::new()).unwrap();
    app.tick();
    assert!(has(&app, "shell 1"), "a local shell");
}

fn opening_with_visible_terminal(tag: &str, saved: &[&str], local: bool) -> App {
    let host = new_host(tag);
    *host.link.lock().unwrap() = Some(unreachable_link());
    let (mut app, _) = app_with(probe_ok());
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch(&format!("cache-{tag}")));
    app.remote.reopen_terminals = saved.iter().map(|name| name.to_string()).collect();
    let root = scratch(&format!("local-{tag}"));
    // The detached test pane never starts a shell on render. Use the real restore path.
    let mut sessions = Vec::new();
    if local {
        sessions.push(serde_json::json!({"name": "saved-local", "cwd": root}));
    }
    let pane = robotou_term::TerminalPane::from_state(&serde_json::json!({
        "root": root, "sessions": sessions, "active": 0
    }));
    app.panes.insert(app.docks.terminal, Box::new(pane));
    crate::app::DockKind::Terminal.set_visible(app.ws.active_tab_mut(), true);
    assert!(app.remote_open_at("dev", Some("/home/deb/p".into())));
    assert!(app.remote.opening_outstanding());
    app
}

#[test]
fn resume_visible_terminal_does_not_spawn_a_local_shell_during_open() {
    let mut app = opening_with_visible_terminal("resume-visible", &[""], false);
    let terminal = app.docks.terminal;
    for _ in 0..2 {
        screen_text(&mut app);
        assert_eq!(app.panes[&terminal].sub_tab_count(), 0);
    }
    settle(&mut app);
    screen_text(&mut app);
    assert!(app.terminal_has("dev (remote)"));
    assert_eq!(app.panes[&terminal].sub_tab_count(), 1);
}

#[test]
fn resume_visible_terminal_does_not_recreate_a_closed_first_host_tab() {
    let mut app = opening_with_visible_terminal("resume-extra", &["2"], false);
    settle(&mut app);
    screen_text(&mut app);
    assert!(app.terminal_has("dev (remote) 2"));
    assert!(!app.terminal_has("dev (remote)"));
    assert_eq!(app.panes[&app.docks.terminal].sub_tab_count(), 1);
}

#[test]
fn resume_visible_terminal_with_no_saved_tabs_starts_on_the_host() {
    let mut app = opening_with_visible_terminal("resume-empty", &[], false);
    screen_text(&mut app);
    assert_eq!(app.panes[&app.docks.terminal].sub_tab_count(), 0);
    settle(&mut app);
    screen_text(&mut app);
    assert!(app.terminal_has("dev (remote)"));
    assert_eq!(app.panes[&app.docks.terminal].sub_tab_count(), 1);
}

#[test]
fn resume_visible_terminal_preserves_a_saved_local_shell() {
    let mut app = opening_with_visible_terminal("resume-mixed", &[""], true);
    screen_text(&mut app);
    assert!(app.terminal_has("saved-local"));
    settle(&mut app);
    screen_text(&mut app);
    assert!(app.terminal_has("saved-local"));
    assert!(app.terminal_has("dev (remote)"));
    assert_eq!(app.panes[&app.docks.terminal].sub_tab_count(), 2);
}

#[test]
fn resume_visible_terminal_allows_a_local_shell_after_cancel() {
    let mut app = opening_with_visible_terminal("resume-cancel", &[""], false);
    screen_text(&mut app);
    assert_eq!(app.panes[&app.docks.terminal].sub_tab_count(), 0);
    app.remote.cancel_opening();
    screen_text(&mut app);
    assert_eq!(app.panes[&app.docks.terminal].sub_tab_count(), 1);
}

#[test]
fn remote_terminal_needs_a_remote_workspace() {
    let (mut app, _) = app_with(probe_ok());
    app.execute("remote.terminal", Vec::new()).unwrap();
    assert!(status_line(&mut app).contains("open a remote workspace first"));
}

#[test]
fn with_a_full_screen_program_the_hint_line_says_esc_goes_to_it() {
    let (mut app, _) = app_with(probe_ok());
    app.execute("panel.toggle_terminal", Vec::new()).unwrap();
    assert!(!bottom_rows(&mut app).1.contains("Esc goes to the program"));
    // The program switches to the alternate screen, as vim, htop and tmux do.
    app.execute("term.run", vec!["\x1b[?1049h".into()]).unwrap();
    let (_, line, _) = bottom_rows(&mut app);
    assert!(line.contains("Esc goes to the program"), "{line}");
    assert!(line.contains("Alt+4 terminal panel"), "{line}");
}

#[test]
fn the_git_panel_follows_the_remote_workspace_and_sessions_keep_the_local_one() {
    let host = new_host("git");
    *host.link.lock().unwrap() = Some(unreachable_link());
    let local = scratch("local-git");
    let mut app = App::new_with_root(&local);
    let git = app.docks.git;
    let local_git = app.panes[&git].save_state();
    let (fake_app, fake) = app_with(probe_ok());
    app.remote.transport = fake;
    app.remote.hosts = fake_app.remote.hosts.clone();
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("cache-git"));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);

    let cache_root = app.files_root();
    assert_eq!(
        app.panes[&git].save_state()["root"],
        cache_root.to_string_lossy().as_ref(),
        "the git panel looks at the remote workspace"
    );
    let saved = app
        .capture()
        .panes
        .into_iter()
        .find(|p| p.id == git)
        .unwrap()
        .state;
    assert_eq!(saved, local_git, "the session keeps the local git panel");

    app.execute("remote.close", Vec::new()).unwrap();
    assert_eq!(app.panes[&git].save_state(), local_git, "and gets it back");
}

#[test]
fn run_in_a_remote_workspace_goes_to_the_host_never_to_a_local_shell() {
    let host = new_host("run");
    *host.link.lock().unwrap() = Some(unreachable_link());
    let mut app = remote_workspace_app(&scratch("local-run"), &scratch("cache-run"));
    let terminal = app.docks.terminal;
    app.execute("term.run", vec!["cargo".into(), "test".into()])
        .unwrap();
    assert!(
        app.panes[&terminal]
            .recent_output_in("dev (remote)", 1)
            .is_some(),
        "the remote terminal was opened for it"
    );
    assert_eq!(
        app.focus,
        crate::app::Focus::Dock(crate::app::DockKind::Terminal)
    );

    // Without a connection it is refused, and no local shell gets it either.
    app.remote.connection.as_mut().unwrap().disconnect();
    let err = app
        .execute("term.run", vec!["make".into()])
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("not run on the host") && err.contains("not connected"),
        "{err}"
    );
    let local: Vec<u8> = app.panes[&terminal]
        .recent_output(50)
        .unwrap_or_default()
        .into_bytes();
    assert!(!String::from_utf8_lossy(&local).contains("make"));
}

/// Runs `command` on `host` with the system `ssh` and returns its output.
fn on_host(host: &str, command: &str) -> String {
    let out = std::process::Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-T", "--", host, command])
        .output()
        .expect("run ssh");
    assert!(
        out.status.success(),
        "{command}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Polls `file` on `host` until it has text, for up to 3 minutes.
fn wait_for_host_file(host: &str, file: &str, app: &mut App) -> String {
    let start = Instant::now();
    loop {
        let text = on_host(host, &format!("cat '{file}' 2>/dev/null || true"));
        if !text.trim().is_empty() {
            return text;
        }
        assert!(
            start.elapsed() < Duration::from_secs(180),
            "{file} never appeared"
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// The M7.4 (MVP) gate, in the app with everything real but the agent's model: the real `ssh`,
/// SFTP, git, tmux and cargo on the host named by `ROBOTOU_TEST_SSH_HOST`. The agent's tool
/// calls are made directly, as a model would ask for them; no model provider is involved.
/// Connect → open the project → edit → save → git diff → build/test → agent edit/test →
/// disconnect/reconnect → back to local, where editing and saving still work.
/// The host project is `~/robotou-remote-test/m7-4-mvp`, made and removed here.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and a real host with git, tmux and cargo"]
fn mvp_gate_on_a_real_host() {
    let host = std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST");
    let home = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home}/robotou-remote-test/m7-4-mvp");
    let session = "robotou-mvp";
    on_host(
        &host,
        &format!(
            "tmux kill-session -t {session} 2>/dev/null; rm -rf '{root}' && \
             mkdir -p '{home}/robotou-remote-test' && \
             \"$HOME/.cargo/bin/cargo\" new -q --lib '{root}' && cd '{root}' && git add -A && \
             git -c user.name=robotou -c user.email=robotou@test.invalid commit -q -m init"
        ),
    );
    let lib_on_host = format!("{root}/src/lib.rs");

    let local = scratch("mvp-local");
    std::fs::write(local.join("notes.txt"), "local notes\n").unwrap();
    let mut app = App::new_with_root(&local);
    app.remote.transport = Arc::new(robotou_remote::OpenSsh::default());
    app.remote.open_files = crate::remote::open_on_server;
    // The real server, over the test host\'s ssh.
    app.remote.linker = None;
    app.remote.cache_base = Some(scratch("mvp-cache"));
    app.remote.hosts = robotou_remote::hosts::profiles_from_toml(&format!(
        "[[remote.hosts]]\nid = 'mvp'\ndestination = '{host}'\nroot = '{root}'\n"
    ))
    .unwrap();
    let terminal = app.docks.terminal;
    app.panes.insert(
        terminal,
        Box::new(robotou_term::TerminalPane::new(local.clone())),
    );

    // Connect and open the project.
    app.execute("remote.open", vec!["mvp".into()]).unwrap();
    wait_until(&mut app, "the workspace never opened", |app| {
        app.tick();
        app.remote.workspace.is_some()
    });

    // Edit and save: the host has it.
    let lib = app.files_root().join("src").join("lib.rs");
    app.open_file(lib.clone());
    editor_text(&mut app, &lib);
    app.execute("editor.insert_text", vec!["// edited in robotou\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    let after_save = on_host(&host, &format!("cat '{lib_on_host}'"));

    // Git diff on the host.
    let (diff_ok, diff) = agent_call(&mut app, "git_diff", serde_json::json!({}));
    let (_, status) = agent_call(&mut app, "git_status", serde_json::json!({}));

    // Build and test on the host, in the remote terminal.
    app.execute("remote.terminal", Vec::new()).unwrap();
    wait_until(
        &mut app,
        "the remote terminal never showed its prompt",
        |app| {
            app.panes[&terminal]
                .recent_output_in("mvp (remote)", 30)
                .is_some_and(|t| t.contains("m7-4-mvp"))
        },
    );
    app.execute(
        "term.run",
        vec!["cargo test -q > run.log 2>&1; echo $? > run.code".into()],
    )
    .unwrap();
    let run_code = wait_for_host_file(&host, &format!("{root}/run.code"), &mut app);
    let run_log = on_host(&host, &format!("cat '{root}/run.log'"));

    // The agent edits and tests on the host.
    app.execute("agent.workspace", vec![]).unwrap();
    let (edit_ok, edit) = agent_call(
        &mut app,
        "edit_file",
        serde_json::json!({"path": "src/lib.rs", "old_text": "left + right", "new_text": "left.wrapping_add(right)"}),
    );
    let (test_ok, agent_test) = agent_call(
        &mut app,
        "run_command",
        serde_json::json!({"command": "cargo test -q 2>&1", "timeout_secs": 170}),
    );
    let (_, found) = agent_call(
        &mut app,
        "search_text",
        serde_json::json!({"pattern": "wrapping_add"}),
    );

    // Disconnect and reconnect; the project opens again and saving still works.
    app.execute("ssh.disconnect", Vec::new()).unwrap();
    let closed = app.remote.workspace.is_none();
    app.execute("remote.open", vec!["mvp".into()]).unwrap();
    wait_until(&mut app, "the workspace never reopened", |app| {
        app.tick();
        app.remote.workspace.is_some()
    });
    app.open_file(lib.clone());
    let reopened = editor_text(&mut app, &lib);
    app.execute("editor.insert_text", vec!["// after reconnecting\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    let after_reconnect = on_host(&host, &format!("cat '{lib_on_host}'"));

    // Back to local: editing and saving a local file works as before.
    app.execute("remote.close", Vec::new()).unwrap();
    let notes = local.join("notes.txt");
    app.open_file(notes.clone());
    editor_text(&mut app, &notes);
    app.execute("editor.insert_text", vec!["edited ".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    let local_after = std::fs::read_to_string(&notes).unwrap();
    let local_ls = on_host(&host, &format!("ls '{root}'"));

    drop(app);
    on_host(
        &host,
        &format!("tmux kill-session -t {session} 2>/dev/null; rm -rf '{root}'"),
    );
    eprintln!("git status on the host:\n{status}\nagent test:\n{agent_test}\nsearch: {found}");

    assert!(
        after_save.starts_with("// edited in robotou\n"),
        "{after_save}"
    );
    assert!(diff_ok && diff.contains("+// edited in robotou"), "{diff}");
    assert!(
        status.contains(" M src/lib.rs") || status.contains("M  src/lib.rs"),
        "{status}"
    );
    assert_eq!(run_code.trim(), "0", "cargo test on the host:\n{run_log}");
    assert!(run_log.contains("test result: ok"), "{run_log}");
    assert!(edit_ok && edit.contains("saved on the host"), "{edit}");
    assert!(
        test_ok && agent_test.starts_with("exit code 0"),
        "{agent_test}"
    );
    assert!(agent_test.contains("test result: ok"), "{agent_test}");
    assert!(found.contains("src/lib.rs:"), "{found}");
    assert!(closed, "disconnecting closed the workspace");
    assert!(reopened.contains("left.wrapping_add(right)"), "{reopened}");
    // The file stayed open in the editor, so the cursor is where it was: only the contents count.
    assert!(
        after_reconnect.contains("// after reconnecting\n")
            && after_reconnect.contains("// edited in robotou\n")
            && after_reconnect.contains("left.wrapping_add(right)"),
        "{after_reconnect}"
    );
    assert_eq!(local_after, "edited local notes\n");
    assert!(
        !local_ls.contains("notes.txt"),
        "nothing local went to the host"
    );
}

/// `ssh` that answers the probe, or fails as an unreachable host while `down` is set.
struct SwitchSsh {
    down: AtomicBool,
    runs: AtomicUsize,
}

impl Transport for SwitchSsh {
    fn run(
        &self,
        _destination: &str,
        _remote_command: &str,
        _timeout: Duration,
        _cancel: &AtomicBool,
    ) -> Result<RunOutput, SshError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if self.down.load(Ordering::SeqCst) {
            return Err(SshError::Unreachable("Connection timed out".into()));
        }
        probe_ok()
    }
}

/// The whole screen as text, one line per row.
fn screen_text(app: &mut App) -> String {
    screen_text_sized(app, 140, 40)
}

/// The screen drawn at `width` × `height`.
fn screen_text_sized(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| ui::render(frame, app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_waiting_debugger_reattaches_after_the_connection_reaches_slow_retries() {
    let host = new_host("debug-reconnect");
    let (_old_run, shared) = crate::agent_remote::server_for_tests();
    let (old_client, _) = shared.client().unwrap();
    let (_fresh_run, fresh) = crate::agent_remote::server_for_tests();
    let (fresh_client, _) = fresh.client().unwrap();
    let links = Mutex::new(std::collections::VecDeque::from([
        Arc::clone(&shared),
        Arc::clone(&fresh),
    ]));
    let (settings, _) = app_with(probe_ok());
    let ssh = Arc::new(SwitchSsh {
        down: AtomicBool::new(false),
        runs: AtomicUsize::new(0),
    });
    let mut app = App::new_with_root(&scratch("debug-reconnect-local"));
    app.remote.transport = ssh.clone();
    app.remote.hosts = settings.remote.hosts.clone();
    app.remote.open_files = open_host_files_on_connection;
    app.remote.cache_base = Some(scratch("debug-reconnect-cache"));
    app.remote.linker = Some(Arc::new(move |_, _, _| {
        Ok(Some(
            links
                .lock()
                .unwrap()
                .pop_front()
                .expect("one server link per connection"),
        ))
    }));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    assert!(Arc::ptr_eq(
        &shared,
        &app.remote.workspace.as_ref().unwrap().host_link().unwrap()
    ));
    *host.link.lock().unwrap() = Some(Arc::clone(&shared));

    let lost = Arc::new(AtomicBool::new(false));
    let watch = Arc::clone(&lost);
    let waiting_link = Arc::clone(&shared);
    let first_generation = shared.generation();
    let (client, _) = robotou_dap::testing::fake_adapter();
    let client = client.with_connection_status(
        Arc::new(move || {
            watch.load(Ordering::SeqCst)
                && (waiting_link.connected().is_none()
                    || waiting_link.generation() == first_generation)
        }),
        Arc::new(|| None),
    );
    app.debug.session = Some(robotou_dap::Session::start(
        client,
        serde_json::json!({}),
        Default::default(),
    ));

    ssh.down.store(true, Ordering::SeqCst);
    old_client.stop().unwrap();
    let start = Instant::now();
    while !old_client.is_closed() {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(1));
    }
    lost.store(true, Ordering::SeqCst);
    app.poll_debug();
    settle(&mut app);
    let mut now = Instant::now();
    for _ in 0..robotou_core::RECONNECT_TRIES {
        now += Duration::from_secs(600);
        app.remote.connection.as_mut().unwrap().poll_at(now);
        settle_connection_at(&mut app, now);
        app.poll_debug();
    }
    assert!(app.remote.connection.as_ref().unwrap().retrying_slowly());
    assert!(app.debug.session.as_ref().unwrap().waiting());
    assert_eq!(ssh.runs.load(Ordering::SeqCst), 5);

    ssh.down.store(false, Ordering::SeqCst);
    now += Duration::from_secs(600);
    app.remote.connection.as_mut().unwrap().poll_at(now);
    settle_connection_at(&mut app, now);
    app.poll_remote();
    wait_until(&mut app, "the debugger did not reattach", |app| {
        app.debug
            .session
            .as_ref()
            .is_some_and(|session| !session.waiting() && !session.ended())
    });
    for _ in 0..5 {
        app.poll_debug();
    }
    assert_eq!(ssh.runs.load(Ordering::SeqCst), 6);
    assert_eq!(shared.generation(), first_generation + 1);
    fresh_client.stop().unwrap();
}

#[test]
fn a_server_that_ends_before_answering_is_a_lost_connection() {
    assert!(crate::remote_files::connection_lost(
        std::io::ErrorKind::UnexpectedEof
    ));
}

#[test]
fn offline_the_cached_copy_opens_and_its_save_goes_out_when_the_host_is_back() {
    let host = new_host("outage");
    let local = scratch("local-o");
    let cache = scratch("cache-o");
    // A first visit leaves a copy of src/main.rs in the cache.
    let mut app = remote_workspace_app(&local, &cache);
    let copy = app.files_root().join("src").join("main.rs");
    app.open_file(copy.clone());
    editor_text(&mut app, &copy);
    drop(app);

    // Next start, the host is unreachable: the copy opens anyway, and says so.
    let ssh = Arc::new(SwitchSsh {
        down: AtomicBool::new(false),
        runs: AtomicUsize::new(0),
    });
    let mut app = remote_workspace_app_with(&local, &cache, ssh.clone());
    host.offline.store(true, Ordering::SeqCst);
    ssh.down.store(true, Ordering::SeqCst);
    app.open_file(copy.clone());
    assert_eq!(editor_text(&mut app, &copy), "fn main() {}\n");
    assert!(status_line(&mut app).contains("offline: src/main.rs"));

    // An edit saved offline stays here, and the connection is checked: it is down.
    app.execute("editor.insert_text", vec!["// offline\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    assert!(matches!(
        state_of(&app, "src/main.rs"),
        Some(crate::remote_files::CopyState::Unsent { .. })
    ));
    wait_until(&mut app, "the connection was never found down", |app| {
        matches!(
            app.remote.connection.as_ref().map(|c| c.state()),
            Some(ConnectionState::Unreachable(_))
        )
    });
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "fn main() {}\n"
    );

    // Run all three quick retries without waiting for their real delays.
    let mut now = Instant::now();
    for _ in 0..robotou_core::RECONNECT_TRIES {
        now += Duration::from_secs(600);
        app.remote.connection.as_mut().unwrap().poll_at(now);
        settle_connection_at(&mut app, now);
    }
    assert!(app.remote.connection.as_ref().unwrap().retrying_slowly());

    // The host comes back: the next slow retry connects, and the queued save goes out by itself.
    host.offline.store(false, Ordering::SeqCst);
    ssh.down.store(false, Ordering::SeqCst);
    now += Duration::from_secs(600);
    app.remote.connection.as_mut().unwrap().poll_at(now);
    settle_connection_at(&mut app, now);
    app.poll_remote();
    wait_until(&mut app, "the queued save never reached the host", |app| {
        state_of(app, "src/main.rs") == Some(crate::remote_files::CopyState::OnHost)
    });
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "// offline\nfn main() {}\n"
    );
}

#[test]
fn remote_diff_shows_the_hosts_text_against_yours() {
    let host = new_host("diff");
    let mut app = remote_workspace_app(&scratch("local-x"), &scratch("cache-x"));
    let copy = app.files_root().join("src").join("main.rs");
    app.open_file(copy.clone());
    editor_text(&mut app, &copy);
    std::fs::write(host.root.join("src/main.rs"), "fn theirs() {}\n").unwrap();
    app.execute("editor.insert_text", vec!["// mine\n".into()])
        .unwrap();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    app.execute("remote.diff", Vec::new()).unwrap();
    wait_until(&mut app, "the diff never opened", |app| {
        screen_text(app).contains("host ↔ yours")
    });
    let screen = screen_text(&mut app);
    assert!(screen.contains("fn theirs() {}"), "{screen}");
    assert!(screen.contains("// mine"), "{screen}");
    // Nothing was replaced on either side.
    assert_eq!(
        std::fs::read_to_string(host.root.join("src/main.rs")).unwrap(),
        "fn theirs() {}\n"
    );
    assert_eq!(
        std::fs::read_to_string(&copy).unwrap(),
        "// mine\nfn main() {}\n"
    );
}

/// Remote LSP on a real host (M7.5): rust-analyzer runs on the host behind ssh, and its paths
/// are mapped to the cache. Going to a definition in a file never opened lands on that file's
/// cached copy, fetched from the host. Needs `ROBOTOU_TEST_SSH_HOST` with rust-analyzer on the
/// login PATH; the project is `~/robotou-remote-test/m7-5-lsp`, made and removed here.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and rust-analyzer on the host"]
fn remote_language_server_on_a_real_host() {
    let host = std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST");
    let home = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home}/robotou-remote-test/m7-5-lsp");
    on_host(
        &host,
        &format!(
            "rm -rf '{root}' && mkdir -p '{home}/robotou-remote-test' && \
             \"$HOME/.cargo/bin/cargo\" new -q --lib --vcs none '{root}' && \
             printf 'mod other;\\npub fn first() -> u32 {{\\n    other::second()\\n}}\\n' > '{root}/src/lib.rs' && \
             printf 'pub fn second() -> u32 {{\\n    2\\n}}\\n' > '{root}/src/other.rs'"
        ),
    );
    let local = scratch("lsp-local");
    let mut app = App::new_with_root(&local);
    app.lsp = robotou_lsp::LspManager::new(robotou_lsp::LspConfig::defaults(), local.clone());
    app.remote.transport = Arc::new(robotou_remote::OpenSsh::default());
    app.remote.open_files = crate::remote::open_on_server;
    // The real server, over the test host\'s ssh.
    app.remote.linker = None;
    app.remote.cache_base = Some(scratch("lsp-cache"));
    app.remote.hosts = robotou_remote::hosts::profiles_from_toml(&format!(
        "[[remote.hosts]]\nid = 'lsp'\ndestination = '{host}'\nroot = '{root}'\n"
    ))
    .unwrap();
    app.execute("remote.open", vec!["lsp".into()]).unwrap();
    wait_until(&mut app, "the workspace never opened", |app| {
        app.tick();
        app.remote.workspace.is_some()
    });
    let cache_root = app.files_root();
    let lib = cache_root.join("src").join("lib.rs");
    let other = cache_root.join("src").join("other.rs");
    app.open_file(lib.clone());
    editor_text(&mut app, &lib);
    assert!(!other.exists(), "other.rs is not fetched yet");

    // Ask for the definition of `second` (line 3, column 12) until rust-analyzer has indexed.
    let start = Instant::now();
    let arg = lib.to_string_lossy().into_owned();
    while !app
        .panes
        .values()
        .any(|p| p.open_file_text(&other).is_some())
    {
        assert!(
            start.elapsed() < Duration::from_secs(180),
            "never went to the definition; servers: {:?}; status: {}",
            app.lsp.status(),
            status_line(&mut app)
        );
        app.show_in_editor("editor.open_at", vec![arg.clone(), "2".into(), "12".into()]);
        app.execute("lsp.goto_definition", Vec::new()).unwrap();
        for _ in 0..100 {
            app.tick();
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let servers = app.lsp.status();
    let other_text = editor_text(&mut app, &other);

    app.execute("remote.close", Vec::new()).unwrap();
    let after_close = app.lsp.status();
    drop(app);
    on_host(&host, &format!("rm -rf '{root}'"));

    assert!(other_text.contains("pub fn second()"), "{other_text}");
    assert!(
        servers.iter().any(|s| s.root == cache_root),
        "the server is the workspace's: {servers:?}"
    );
    assert!(
        after_close.iter().all(|s| s.root != cache_root),
        "closing the workspace stops it: {after_close:?}"
    );
}

/// Ticks `app` until `done`, for up to `secs` seconds.
#[cfg(unix)]
fn wait_for(app: &mut App, secs: u64, what: &str, mut done: impl FnMut(&mut App) -> bool) {
    let start = Instant::now();
    while !done(app) {
        assert!(
            start.elapsed() < Duration::from_secs(secs),
            "{what}; status: {}",
            status_line(app)
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The first bytes a TCP server on `127.0.0.1:port` sends, if it answers within 5 s.
#[cfg(unix)]
fn banner(port: u16) -> Option<String> {
    use std::io::Read;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut buf = [0u8; 64];
    let n = stream.read(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// A test's own way to `ROBOTOU_TEST_SSH_HOST` (`user@address`, port 22) that can be cut like a
/// dropped network: every `ssh` run with [`FlakyLink::ssh`] uses a config made here (`ssh -F`)
/// whose host alias `gate-host` connects through `nc`, unless a flag file exists. Host keys are
/// checked as usual; the user's SSH setup is not touched.
#[cfg(unix)]
struct FlakyLink {
    config: PathBuf,
    down: PathBuf,
    ssh: robotou_remote::OpenSsh,
}

#[cfg(unix)]
impl FlakyLink {
    fn new(name: &str, host: &str) -> FlakyLink {
        let (user, address) = host
            .split_once('@')
            .expect("ROBOTOU_TEST_SSH_HOST is user@address");
        let dir = scratch(&format!("{name}-ssh"));
        let down = dir.join("down");
        let config = dir.join("ssh_config");
        std::fs::write(
            &config,
            format!(
                "Host gate-host\n  HostName {address}\n  User {user}\n  \
                 ProxyCommand sh -c 'test -e {} && exit 1; exec nc %h %p'\n",
                down.display()
            ),
        )
        .unwrap();
        let ssh = robotou_remote::OpenSsh::new(robotou_remote::SshOptions {
            config_file: Some(config.clone()),
            ..robotou_remote::SshOptions::default()
        });
        FlakyLink { config, down, ssh }
    }

    /// The pids of the `ssh` processes started with this link's config.
    fn ssh_pids(&self) -> Vec<String> {
        let ours = std::process::Command::new("pgrep")
            .args(["-f", &self.config.to_string_lossy()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&ours.stdout)
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    /// Down: new connections are refused, and the proxies under this link's `ssh` processes
    /// (and only theirs) end, so each `ssh` loses its connection as on a dropped network.
    fn cut(&self) {
        std::fs::write(&self.down, "").unwrap();
        for pid in self.ssh_pids() {
            let _ = std::process::Command::new("pkill")
                .args(["-P", &pid])
                .status();
        }
    }

    /// Up again.
    fn mend(&self) {
        let _ = std::fs::remove_file(&self.down);
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum RelayMode {
    Mended,
    Frozen,
    Refusing,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct RelayState {
    mode: RelayMode,
    epoch: u64,
    hold_server_bytes: bool,
    /// Connections of an epoch before this one go silent and stay open: a changed address.
    silent_before: u64,
}

#[cfg(target_os = "linux")]
struct RelayPair {
    client: std::net::TcpStream,
    server: std::net::TcpStream,
}

#[cfg(target_os = "linux")]
impl RelayPair {
    fn close(&self) {
        let _ = self.client.shutdown(std::net::Shutdown::Both);
        let _ = self.server.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(target_os = "linux")]
struct RelayControl {
    state: Mutex<RelayState>,
    pairs: Mutex<Vec<std::sync::Weak<RelayPair>>>,
    stop: AtomicBool,
    held: AtomicUsize,
    /// Once this file contains this unique text, stop server-to-client bytes before the save
    /// reply can cross the relay.
    hold_after: Mutex<Option<(PathBuf, String)>>,
    frozen_accepts: AtomicUsize,
    refused_accepts: AtomicUsize,
}

#[cfg(target_os = "linux")]
impl RelayControl {
    fn state(&self) -> RelayState {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn close_pairs(&self) {
        let mut pairs = self.pairs.lock().unwrap_or_else(|e| e.into_inner());
        pairs.retain(|pair| match pair.upgrade() {
            Some(pair) => {
                pair.close();
                true
            }
            None => false,
        });
    }

    fn active(&self) -> usize {
        let mut pairs = self.pairs.lock().unwrap_or_else(|e| e.into_inner());
        pairs.retain(|pair| pair.strong_count() > 0);
        pairs.len() + self.held.load(Ordering::SeqCst)
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum RelayAction {
    Pass,
    Pause,
    Close,
}

#[cfg(target_os = "linux")]
fn relay_action(control: &RelayControl, epoch: u64, server_to_client: bool) -> RelayAction {
    if control.stop.load(Ordering::SeqCst) {
        return RelayAction::Close;
    }
    if server_to_client {
        let should_hold = control
            .hold_after
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|(path, needle)| {
                std::fs::read_to_string(path).is_ok_and(|text| text.contains(needle))
            });
        if should_hold {
            control
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .hold_server_bytes = true;
            *control.hold_after.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    let state = control.state();
    if state.mode == RelayMode::Frozen || epoch < state.silent_before {
        return RelayAction::Pause;
    }
    if state.epoch != epoch {
        return RelayAction::Close;
    }
    if server_to_client && state.hold_server_bytes {
        RelayAction::Pause
    } else {
        RelayAction::Pass
    }
}

/// Carries one direction of one relayed connection. Short nonblocking reads let a freeze stop
/// traffic already in flight; bytes read just before it are discarded when the address mends.
#[cfg(target_os = "linux")]
fn relay_pump(
    mut source: std::net::TcpStream,
    mut target: std::net::TcpStream,
    pair: Arc<RelayPair>,
    control: Arc<RelayControl>,
    epoch: u64,
    server_to_client: bool,
) {
    use std::io::{ErrorKind, Read as _, Write as _};

    let _ = source.set_nonblocking(true);
    let _ = target.set_nonblocking(true);
    let mut buf = [0u8; 64 * 1024];
    let (mut first, mut last) = (0, 0);
    loop {
        match relay_action(&control, epoch, server_to_client) {
            RelayAction::Close => break,
            RelayAction::Pause => {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            RelayAction::Pass => {}
        }
        if first == last {
            match source.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    first = 0;
                    last = n;
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(_) => break,
            }
        }
        match relay_action(&control, epoch, server_to_client) {
            RelayAction::Close => break,
            RelayAction::Pause => continue,
            RelayAction::Pass => {}
        }
        match target.write(&buf[first..last]) {
            Ok(0) => break,
            Ok(n) => first += n,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break,
        }
    }
    pair.close();
}

/// A loopback TCP relay with the failures a changed address can present. A mend always gets a
/// new epoch and closes every old connection, so frozen streams can never start moving again.
#[cfg(target_os = "linux")]
struct OutageRelay {
    port: u16,
    control: Arc<RelayControl>,
    listener: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl OutageRelay {
    fn start(target: std::net::SocketAddr) -> OutageRelay {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let control = Arc::new(RelayControl {
            state: Mutex::new(RelayState {
                mode: RelayMode::Mended,
                epoch: 1,
                hold_server_bytes: false,
                silent_before: 0,
            }),
            pairs: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
            held: AtomicUsize::new(0),
            hold_after: Mutex::new(None),
            frozen_accepts: AtomicUsize::new(0),
            refused_accepts: AtomicUsize::new(0),
        });
        let relay = Arc::clone(&control);
        let thread = std::thread::spawn(move || loop {
            if relay.stop.load(Ordering::SeqCst) {
                break;
            }
            let client = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(_) => break,
            };
            let _ = client.set_nodelay(true);
            let state = relay.state();
            match state.mode {
                RelayMode::Refusing => {
                    relay.refused_accepts.fetch_add(1, Ordering::SeqCst);
                    let _ = client.shutdown(std::net::Shutdown::Both);
                }
                RelayMode::Frozen => {
                    relay.frozen_accepts.fetch_add(1, Ordering::SeqCst);
                    relay.held.fetch_add(1, Ordering::SeqCst);
                    let held = Arc::clone(&relay);
                    std::thread::spawn(move || {
                        loop {
                            let now = held.state();
                            if held.stop.load(Ordering::SeqCst)
                                || now.mode != RelayMode::Frozen
                                || now.epoch != state.epoch
                            {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        let _ = client.shutdown(std::net::Shutdown::Both);
                        held.held.fetch_sub(1, Ordering::SeqCst);
                    });
                }
                RelayMode::Mended => {
                    let Ok(server) =
                        std::net::TcpStream::connect_timeout(&target, Duration::from_secs(2))
                    else {
                        let _ = client.shutdown(std::net::Shutdown::Both);
                        continue;
                    };
                    let _ = server.set_nodelay(true);
                    let pair = Arc::new(RelayPair {
                        client: client.try_clone().unwrap(),
                        server: server.try_clone().unwrap(),
                    });
                    relay
                        .pairs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(Arc::downgrade(&pair));
                    let client_back = client.try_clone().unwrap();
                    let server_back = server.try_clone().unwrap();
                    let up = (Arc::clone(&pair), Arc::clone(&relay));
                    std::thread::spawn(move || {
                        relay_pump(client, server, up.0, up.1, state.epoch, false)
                    });
                    let down = (Arc::clone(&pair), Arc::clone(&relay));
                    std::thread::spawn(move || {
                        relay_pump(server_back, client_back, down.0, down.1, state.epoch, true)
                    });
                }
            }
        });
        OutageRelay {
            port,
            control,
            listener: Some(thread),
        }
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn cut(&self) {
        {
            let mut state = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
            state.epoch = state.epoch.wrapping_add(1);
            state.mode = RelayMode::Refusing;
            state.hold_server_bytes = false;
            state.silent_before = 0;
        }
        *self
            .control
            .hold_after
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.control.close_pairs();
    }

    fn freeze(&self) {
        let mut state = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        state.epoch = state.epoch.wrapping_add(1);
        state.mode = RelayMode::Frozen;
    }

    /// The client's address changes, as when a VPN reconnects: every open connection goes
    /// silent without ever being closed (no FIN, no reset), while new ones work at once.
    fn move_address(&self) {
        let mut state = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        state.epoch = state.epoch.wrapping_add(1);
        state.silent_before = state.epoch;
        state.mode = RelayMode::Mended;
        state.hold_server_bytes = false;
    }

    /// The host gives up on the connections left silent by [`Self::move_address`] (as sshd
    /// does after its keepalives): they close.
    fn end_silent(&self) {
        self.control
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .silent_before = 0;
    }

    /// Refuses new connections but leaves connections of this epoch alone.
    fn refuse_new(&self) {
        let mut state = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
        state.mode = RelayMode::Refusing;
        state.hold_server_bytes = false;
    }

    fn mend(&self) {
        {
            let mut state = self.control.state.lock().unwrap_or_else(|e| e.into_inner());
            state.epoch = state.epoch.wrapping_add(1);
            state.mode = RelayMode::Mended;
            state.hold_server_bytes = false;
            state.silent_before = 0;
        }
        *self
            .control
            .hold_after
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.control.close_pairs();
    }

    /// Lets a request reach the server, then holds bytes once its write is visible, so the answer
    /// to that particular save is unknown to the client.
    fn hold_server_bytes_after(&self, path: PathBuf, needle: String) {
        *self
            .control
            .hold_after
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((path, needle));
    }

    fn active(&self) -> usize {
        self.control.active()
    }

    fn frozen_accepts(&self) -> usize {
        self.control.frozen_accepts.load(Ordering::SeqCst)
    }

    fn refused_accepts(&self) -> usize {
        self.control.refused_accepts.load(Ordering::SeqCst)
    }
}

#[cfg(target_os = "linux")]
impl Drop for OutageRelay {
    fn drop(&mut self) {
        self.control.stop.store(true, Ordering::SeqCst);
        self.control.close_pairs();
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
        let start = Instant::now();
        while self.control.active() > 0 && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_processes() -> Vec<(u32, u32, Vec<String>, PathBuf)> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_string_lossy().parse::<u32>().ok()?;
            let status = std::fs::read_to_string(entry.path().join("status")).ok()?;
            let parent = status.lines().find_map(|line| {
                line.strip_prefix("PPid:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u32>()
                    .ok()
            })?;
            let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
            let args = cmdline
                .split(|byte| *byte == 0)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect();
            let exe = std::fs::read_link(entry.path().join("exe")).unwrap_or_default();
            Some((pid, parent, args, exe))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn descendants(root: u32) -> Vec<u32> {
    let processes = linux_processes();
    let mut all = vec![root];
    let mut at = 0;
    while at < all.len() {
        let parent = all[at];
        for (pid, ppid, _, _) in &processes {
            if *ppid == parent && !all.contains(pid) {
                all.push(*pid);
            }
        }
        at += 1;
    }
    all
}

/// Ends exactly these process trees, by pid. Every root passed here has a path or pid made by
/// this fixture; no process is selected by a general name.
#[cfg(target_os = "linux")]
fn end_process_trees(roots: &[u32]) {
    let mut pids: Vec<u32> = roots.iter().flat_map(|root| descendants(*root)).collect();
    pids.sort_unstable();
    pids.dedup();
    pids.retain(|pid| *pid != std::process::id());
    for signal in ["-TERM", "-KILL"] {
        for pid in pids.iter().rev() {
            if std::path::Path::new(&format!("/proc/{pid}")).exists() {
                let _ = std::process::Command::new("kill")
                    .args([signal, &pid.to_string()])
                    .status();
            }
        }
        let until = Instant::now() + Duration::from_secs(1);
        while pids
            .iter()
            .any(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists())
            && Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(target_os = "linux")]
fn processes_with_arg(program: &str, arg: &std::path::Path) -> Vec<u32> {
    let arg = arg.to_string_lossy();
    linux_processes()
        .into_iter()
        .filter(|(_, _, args, exe)| {
            exe.file_name().is_some_and(|name| name == program)
                && args.iter().any(|value| value == arg.as_ref())
        })
        .map(|(pid, _, _, _)| pid)
        .collect()
}

#[cfg(target_os = "linux")]
fn built_robotou() -> PathBuf {
    if let Some(path) = std::env::var_os("ROBOTOU_TEST_EXE").map(PathBuf::from) {
        assert!(
            path.is_file(),
            "ROBOTOU_TEST_EXE is not a file: {}",
            path.display()
        );
        return path;
    }
    if let Some(path) = option_env!("CARGO_BIN_EXE_robotou").map(PathBuf::from) {
        if path.is_file() {
            return path;
        }
    }
    let current = std::env::current_exe().unwrap();
    for parent in current.ancestors() {
        if matches!(
            parent.file_name().and_then(|name| name.to_str()),
            Some("debug" | "release")
        ) {
            let candidate = parent.join(format!("robotou{}", std::env::consts::EXE_SUFFIX));
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    panic!(
        "no robotou binary beside {}; run this with cargo test (or set ROBOTOU_TEST_EXE)",
        current.display()
    );
}

#[cfg(target_os = "linux")]
fn outage_sshd_access(
    home: &std::path::Path,
    robotou_home: &std::path::Path,
    public_key: &str,
) -> (String, String) {
    (
        public_key.to_string(),
        format!(
            "PermitUserEnvironment no\nSetEnv HOME={} ROBOTOU_HOME={}\n",
            home.display(),
            robotou_home.display()
        ),
    )
}

#[cfg(target_os = "linux")]
#[test]
fn the_outage_sshd_does_not_read_the_accounts_ssh_environment() {
    let (authorized, config) = outage_sshd_access(
        std::path::Path::new("/fixture/home"),
        std::path::Path::new("/fixture/data"),
        "ssh-ed25519 fixture-key fixture\n",
    );
    assert_eq!(authorized, "ssh-ed25519 fixture-key fixture\n");
    assert!(!authorized.contains("environment="));
    assert!(config.contains("PermitUserEnvironment no\n"));
    assert!(config.contains("SetEnv HOME=/fixture/home ROBOTOU_HOME=/fixture/data\n"));
}

/// An sshd, remote HOME, robotou server and relay belonging only to this test.
#[cfg(target_os = "linux")]
struct OutageSshd {
    dir: PathBuf,
    home: PathBuf,
    project: PathBuf,
    config: PathBuf,
    installed: PathBuf,
    sshd: Option<std::process::Child>,
    relay: OutageRelay,
    sshd_port: u16,
}

#[cfg(target_os = "linux")]
impl OutageSshd {
    fn start() -> OutageSshd {
        use std::os::unix::fs::PermissionsExt as _;
        use std::process::Stdio;

        let dir = scratch("outage-rehearsal");
        let home = dir.join("home");
        let project = home.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(project.join("notes.txt"), "start\n").unwrap();
        std::fs::write(project.join("other.txt"), "another file\n").unwrap();

        let host_key = dir.join("host_ed25519");
        let client_key = dir.join("client_ed25519");
        for key in [&host_key, &client_key] {
            let out = std::process::Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(key)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "ssh-keygen {}: {}",
                key.display(),
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let installed = home.join(".robotou/bin/robotou");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::copy(built_robotou(), &installed).unwrap();
        std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o700)).unwrap();
        let robotou_home = home.join("robotou-data");
        let public = std::fs::read_to_string(client_key.with_extension("pub")).unwrap();
        let (authorized_text, server_environment) =
            outage_sshd_access(&home, &robotou_home, &public);
        let authorized = dir.join("authorized_keys");
        std::fs::write(&authorized, authorized_text).unwrap();

        let sshd_port = free_port();
        let relay = OutageRelay::start(([127, 0, 0, 1], sshd_port).into());
        let pid_file = dir.join("sshd.pid");
        let sshd_config = dir.join("sshd_config");
        let user = std::env::var("USER").unwrap_or_else(|_| {
            let out = std::process::Command::new("id")
                .arg("-un")
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        });
        std::fs::write(
            &sshd_config,
            format!(
                "Port {sshd_port}\n\
                 ListenAddress 127.0.0.1\n\
                 HostKey {}\n\
                 PidFile {}\n\
                 AuthorizedKeysFile {}\n\
                 StrictModes no\n\
                 {server_environment}\
                 UsePAM no\n\
                 PasswordAuthentication no\n\
                 KbdInteractiveAuthentication no\n\
                 PubkeyAuthentication yes\n\
                 PermitRootLogin no\n\
                 AllowUsers {user}\n\
                 PrintMotd no\n\
                 PrintLastLog no\n\
                 PermitUserRC no\n\
                 X11Forwarding no\n\
                 AllowAgentForwarding no\n\
                 AllowTcpForwarding no\n\
                 Subsystem sftp internal-sftp\n",
                host_key.display(),
                pid_file.display(),
                authorized.display()
            ),
        )
        .unwrap();
        let checked = std::process::Command::new("/usr/sbin/sshd")
            .args(["-t", "-f"])
            .arg(&sshd_config)
            .output()
            .unwrap();
        assert!(
            checked.status.success(),
            "sshd config: {}",
            String::from_utf8_lossy(&checked.stderr)
        );
        let log_path = dir.join("sshd.log");
        let config = dir.join("ssh_config");
        let log = std::fs::File::create(&log_path).unwrap();
        let sshd = std::process::Command::new("/usr/sbin/sshd")
            .args(["-D", "-e", "-f"])
            .arg(&sshd_config)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap();
        // Own the child before any remaining setup can fail, so unwinding always reaches the
        // fixture's pid-scoped cleanup.
        let mut fixture = OutageSshd {
            dir,
            home,
            project,
            config,
            installed,
            sshd: Some(sshd),
            relay,
            sshd_port,
        };
        let started = Instant::now();
        loop {
            if std::net::TcpStream::connect(("127.0.0.1", sshd_port)).is_ok() {
                break;
            }
            if let Some(status) = fixture.sshd.as_mut().unwrap().try_wait().unwrap() {
                panic!(
                    "sshd ended {status}: {}",
                    std::fs::read_to_string(&log_path).unwrap_or_default()
                );
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "sshd did not listen: {}",
                std::fs::read_to_string(&log_path).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        let known_hosts = fixture.dir.join("known_hosts");
        let host_public = std::fs::read_to_string(host_key.with_extension("pub")).unwrap();
        let fields: Vec<&str> = host_public.split_whitespace().collect();
        std::fs::write(
            &known_hosts,
            format!("robotou-outage {} {}\n", fields[0], fields[1]),
        )
        .unwrap();
        std::fs::write(
            &fixture.config,
            format!(
                "Host outage-direct\n\
                   Port {sshd_port}\n\
                 Host outage-host outage-direct\n\
                   HostName 127.0.0.1\n\
                   Port {}\n\
                   User {user}\n\
                   IdentityFile {}\n\
                   IdentitiesOnly yes\n\
                   IdentityAgent none\n\
                   HostKeyAlias robotou-outage\n\
                   UserKnownHostsFile {}\n\
                   GlobalKnownHostsFile /dev/null\n\
                   StrictHostKeyChecking yes\n\
                   CheckHostIP no\n\
                   UpdateHostKeys no\n",
                fixture.relay.port(),
                client_key.display(),
                known_hosts.display()
            ),
        )
        .unwrap();
        let out = fixture
            .ssh()
            .run(
                "outage-host",
                "printf '%s\\n%s' \"$HOME\" \"$ROBOTOU_HOME\"",
                Duration::from_secs(10),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{}\n{}", fixture.home.display(), robotou_home.display())
        );
        fixture
    }

    fn ssh(&self) -> robotou_remote::OpenSsh {
        robotou_remote::OpenSsh::new(robotou_remote::SshOptions {
            config_file: Some(self.config.clone()),
            ..robotou_remote::SshOptions::default()
        })
    }

    fn ssh_pids(&self) -> Vec<u32> {
        processes_with_arg("ssh", &self.config)
    }

    fn bridge_pids(&self) -> Vec<u32> {
        linux_processes()
            .into_iter()
            .filter(|(_, _, args, exe)| {
                exe == &self.installed
                    && args
                        .windows(2)
                        .any(|words| words[0] == "server" && words[1] == "stdio")
            })
            .map(|(pid, _, _, _)| pid)
            .collect()
    }

    fn stop_server(&self) {
        use std::process::Stdio;
        let Some(command) = self.installed.to_str() else {
            return;
        };
        let Ok(mut child) = std::process::Command::new("ssh")
            .arg("-F")
            .arg(&self.config)
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=2",
                "outage-host",
                "--",
                &format!("{command} server stop"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        let until = Instant::now() + Duration::from_secs(5);
        while child.try_wait().ok().flatten().is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn with_hosted_lost_reply(
    saved: &str,
    run: impl FnOnce(
        std::sync::Arc<robotou_remote::HostLink>,
        std::sync::Arc<robotou_remote::HostLink>,
        &std::path::Path,
    ),
) {
    let fixture = OutageSshd::start();
    let open = |host| {
        robotou_remote::connection::link_once(&fixture.ssh(), host)
            .unwrap()
            .0
    };
    // Only one client crosses the relay. Hold its reply once the explicit
    // save reaches disk, then retire that connection before any bytes resume.
    let desk = open("outage-host");
    let peer = open("outage-direct");
    let relay = &fixture.relay;
    relay.hold_server_bytes_after(fixture.project.join("notes.txt"), saved.into());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let until = Instant::now() + Duration::from_secs(15);
            while !relay.control.state().hold_server_bytes && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            let held = relay.control.state().hold_server_bytes;
            relay.mend();
            assert!(
                held,
                "did not observe a committed write before cutting the reply"
            );
        });
        run(desk, peer, &fixture.project);
    });
}

#[cfg(target_os = "linux")]
pub(crate) fn with_hosted_outage(
    run: impl FnOnce(std::sync::Arc<robotou_remote::HostLink>, &std::path::Path, &dyn Fn(), &dyn Fn()),
) {
    let fixture = OutageSshd::start();
    let (link, _) = robotou_remote::connection::link_once(&fixture.ssh(), "outage-host").unwrap();
    run(link, &fixture.project, &|| fixture.relay.cut(), &|| {
        fixture.relay.mend()
    });
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a built robotou and local OpenSSH server; uses an isolated loopback sshd"]
fn hosted_document_outlives_the_first_ssh_link_and_rejoins_after_an_outage() {
    use robotou_server::collab::Request;
    let fixture = OutageSshd::start();
    let connect = || {
        robotou_remote::connection::link_once(&fixture.ssh(), "outage-host")
            .unwrap()
            .0
    };
    let join = |device: &str| Request {
        root: fixture.project.to_str().unwrap().into(),
        session: "project".into(),
        path: "notes.txt".into(),
        device: device.into(),
        known: None,
        cursor: None,
        edit: None,
        save: false,
    };
    let first = connect();
    let second = connect();
    let base = first.with(|c| c.collaborate(join("desk"))).unwrap();
    assert_eq!(base.text.as_deref(), Some("start\n"));
    let other = second.with(|c| c.collaborate(join("laptop"))).unwrap();
    assert_eq!(other.version, base.version);
    let edited = first
        .with_once(|c| {
            c.collaborate(Request {
                known: Some(base.version),
                edit: Some("同步\n".into()),
                cursor: Some(2),
                ..join("desk")
            })
        })
        .unwrap();
    drop(first);
    let progress = second
        .with(|c| c.collab_progress(fixture.project.to_str().unwrap(), "project"))
        .unwrap()
        .unwrap();
    assert_eq!(progress.path, "notes.txt");
    assert_eq!(progress.cursor, Some(2));
    assert_eq!(progress.version, edited.version);
    let received = second
        .with(|c| {
            c.collaborate(Request {
                known: Some(other.version),
                ..join("laptop")
            })
        })
        .unwrap();
    assert_eq!(received.text.as_deref(), Some("同步\n"));
    assert_eq!(received.version, edited.version);
    let path = fixture.project.join("notes.txt");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "start\n");
    let saved = second
        .with_once(|c| {
            c.collaborate(Request {
                known: Some(received.version),
                edit: Some("同步 after exit\n".into()),
                save: true,
                ..join("laptop")
            })
        })
        .unwrap();
    assert!(!saved.dirty && !saved.conflict);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "同步 after exit\n");
    let unsaved = second
        .with_once(|c| {
            c.collaborate(Request {
                known: Some(saved.version),
                edit: Some("before cut\n".into()),
                ..join("laptop")
            })
        })
        .unwrap();
    let prior = second.connected().unwrap();
    fixture.relay.cut();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !prior.is_closed() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(prior.is_closed());
    fixture.relay.mend();
    let resumed = second
        .with(|c| {
            c.collaborate(Request {
                known: Some(saved.version),
                ..join("laptop")
            })
        })
        .unwrap();
    assert_eq!(resumed.version, unsaved.version);
    assert_eq!(resumed.text.as_deref(), Some("before cut\n"));
    assert!(resumed.dirty);
    let returning = connect().with(|c| c.collaborate(join("desk"))).unwrap();
    assert_eq!(returning.text, resumed.text);
    assert_eq!(returning.version, resumed.version);
    let saved = second
        .with_once(|c| {
            c.collaborate(Request {
                known: Some(resumed.version),
                save: true,
                ..join("laptop")
            })
        })
        .unwrap();
    assert!(!saved.dirty && !saved.conflict);
}

#[cfg(target_os = "linux")]
impl Drop for OutageSshd {
    fn drop(&mut self) {
        self.relay.mend();
        self.stop_server();
        let ssh = self.ssh_pids();
        end_process_trees(&ssh);
        let servers: Vec<u32> = linux_processes()
            .into_iter()
            .filter(|(_, _, args, exe)| {
                exe == &self.installed
                    || args
                        .first()
                        .is_some_and(|arg| arg == &self.installed.to_string_lossy())
            })
            .map(|(pid, _, _, _)| pid)
            .collect();
        end_process_trees(&servers);
        if let Some(mut sshd) = self.sshd.take() {
            end_process_trees(&[sshd.id()]);
            let _ = sshd.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct UiTimes {
    tick: Duration,
    key: Duration,
    key_name: &'static str,
    ticks: usize,
    keys: usize,
}

#[cfg(target_os = "linux")]
impl UiTimes {
    fn exercise(&mut self, app: &mut App) {
        const LIMIT: Duration = Duration::from_millis(100);
        let started = Instant::now();
        app.tick();
        let elapsed = started.elapsed();
        self.tick = self.tick.max(elapsed);
        assert!(elapsed < LIMIT, "app.tick blocked for {elapsed:?}");
        self.ticks += 1;
    }

    fn key(&mut self, app: &mut App, key: KeyEvent, name: &'static str) {
        const LIMIT: Duration = Duration::from_millis(100);
        let started = Instant::now();
        app.handle_key(key);
        let elapsed = started.elapsed();
        if elapsed > self.key {
            self.key = elapsed;
            self.key_name = name;
        }
        assert!(elapsed < LIMIT, "{name} blocked for {elapsed:?}");
        self.keys += 1;
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct OutageSeen {
    status: bool,
    terminal: bool,
    last_status: String,
}

#[cfg(target_os = "linux")]
fn observe_outage(app: &mut App, seen: &mut OutageSeen) {
    let line = status_line(app);
    seen.status |= ["connecting", "unreachable", "gave up", "not on host"]
        .iter()
        .any(|text| line.contains(text));
    seen.last_status = line;
    let terminal = app.panes[&app.docks.terminal]
        .recent_output_in("outage (remote)", 200)
        .unwrap_or_default();
    seen.terminal |= terminal.contains("connection lost")
        || terminal.contains("cannot reconnect")
        || terminal.contains("gave up");
}

#[cfg(target_os = "linux")]
fn wait_responsive(
    app: &mut App,
    times: &mut UiTimes,
    timeout: Duration,
    what: &str,
    mut done: impl FnMut(&mut App) -> bool,
) {
    let started = Instant::now();
    while !done(app) {
        assert!(started.elapsed() < timeout, "{what}: {}", status_line(app));
        times.exercise(app);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn short_banner(port: u16) -> Option<String> {
    use std::io::Read as _;
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream =
        std::net::TcpStream::connect_timeout(&address, Duration::from_millis(300)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    let mut bytes = [0; 32];
    let read = stream.read(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes[..read]).into_owned())
}

#[cfg(target_os = "linux")]
fn resource_use_returns(
    app: &mut App,
    fixture: &OutageSshd,
    baseline: (usize, usize, usize),
    ssh_baseline: usize,
    bridge_baseline: usize,
    relay_baseline: usize,
    times: &mut UiTimes,
) -> (usize, usize, usize) {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        times.exercise(app);
        let now = process_use();
        if now.0 <= baseline.0
            && now.1 <= baseline.1
            && fixture.ssh_pids().len() <= ssh_baseline
            && fixture.bridge_pids().len() <= bridge_baseline
            && fixture.relay.active() <= relay_baseline
        {
            return now;
        }
        assert!(
            Instant::now() < until,
            "resources did not return: fds {} -> {}, threads {} -> {}, ssh {} -> {}, bridges {} -> {}, relay {} -> {}",
            baseline.0,
            now.0,
            baseline.1,
            now.1,
            ssh_baseline,
            fixture.ssh_pids().len(),
            bridge_baseline,
            fixture.bridge_pids().len(),
            relay_baseline,
            fixture.relay.active()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
enum RehearsalFailure {
    Cut,
    Freeze,
    FreezeAfterSave,
}

#[cfg(target_os = "linux")]
struct RehearsalCycle {
    name: &'static str,
    failure: RehearsalFailure,
    duration: Duration,
    long: bool,
}

/// A real App, robotou server, terminal and forward against an unprivileged sshd on loopback.
/// The two long outages run past the quick retries and through several once-a-minute tries.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "starts its own sshd and rehearses two outages of more than five minutes"]
fn cut_and_frozen_connections_to_our_own_sshd_keep_the_remote_workspace() {
    use robotou_remote::ConnectionState;

    const CHILD: &str = "ROBOTOU_OUTAGE_REHEARSAL_CHILD";
    const TEST: &str =
        "remote_tests::cut_and_frozen_connections_to_our_own_sshd_keep_the_remote_workspace";
    const SHORT: Duration = Duration::from_secs(2);
    const LONG: Duration = Duration::from_secs(5 * 60 + 10);

    if std::env::var_os(CHILD).is_none() {
        let client_home = tempfile::tempdir().unwrap();
        let home = client_home.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(TEST)
            .args(["--ignored", "--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(robotou_core::config::HOME_ENV, client_home.path())
            .env("HOME", home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .status()
            .unwrap();
        assert!(status.success(), "isolated outage rehearsal ended {status}");
        return;
    }
    assert!(std::env::var_os(robotou_core::config::HOME_ENV).is_some());

    let fixture = OutageSshd::start();
    let local = fixture.dir.join("local");
    let cache = fixture.dir.join("cache");
    std::fs::create_dir_all(&local).unwrap();
    let forward_port = free_port();
    let ssh = fixture.ssh();
    let mut app = App::new_with_root(&local);
    app.remote.ssh = ssh.clone();
    app.remote.transport = Arc::new(ssh);
    app.remote.open_files = crate::remote::open_on_server;
    app.remote.linker = None;
    app.remote.cache_base = Some(cache);
    app.remote.hosts = robotou_remote::hosts::profiles_from_toml(&format!(
        "[[remote.hosts]]\nid = 'outage'\ndestination = 'outage-host'\nroot = '{}'\n\
         forwards = ['{forward_port}:localhost:{}']\n",
        fixture.project.display(),
        fixture.sshd_port
    ))
    .unwrap();
    let terminal = app.docks.terminal;
    app.panes.insert(
        terminal,
        Box::new(robotou_term::TerminalPane::new(local.clone())),
    );

    app.execute("remote.open", vec!["outage".into()]).unwrap();
    wait_for(&mut app, 60, "the fixture workspace never opened", |app| {
        app.remote.workspace.is_some()
    });
    let notes = app.files_root().join("notes.txt");
    app.open_file(notes.clone());
    editor_text(&mut app, &notes);
    wait_for(&mut app, 30, "the fixture forward never came up", |_| {
        short_banner(forward_port).is_some_and(|banner| banner.starts_with("SSH-"))
    });

    app.execute("remote.terminal", Vec::new()).unwrap();
    wait_for(&mut app, 30, "the host terminal did not open", |app| {
        app.panes[&terminal]
            .recent_output_in("outage (remote)", 30)
            .is_some_and(|text| text.contains("project"))
    });
    app.execute(
        "term.run",
        vec!["ROBOTOU_OUTAGE_TOKEN=kept42; export ROBOTOU_OUTAGE_TOKEN; echo shell-before-$ROBOTOU_OUTAGE_TOKEN".into()],
    )
    .unwrap();
    let shell_started = Instant::now();
    loop {
        app.tick();
        let output = app.panes[&app.docks.terminal]
            .recent_output_in("outage (remote)", 100)
            .unwrap_or_default();
        if output.contains("shell-before-kept42") {
            break;
        }
        if shell_started.elapsed() >= Duration::from_secs(30) {
            let sessions = app
                .remote
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.host_link())
                .and_then(|link| link.try_with(|client| client.list()).ok());
            panic!("the host shell did not answer; output {output:?}; sessions {sessions:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    app.focus = crate::app::Focus::Dock(crate::app::DockKind::Terminal);
    app.execute("remote.terminal_new", vec!["closing".into()])
        .unwrap();
    wait_for(
        &mut app,
        30,
        "the disposable terminal did not open",
        |app| {
            app.panes[&terminal]
                .recent_output_in("outage (remote) closing", 30)
                .is_some_and(|text| text.contains("project"))
        },
    );
    app.open_file(notes.clone());
    app.focus = crate::app::Focus::Center;

    std::thread::sleep(Duration::from_secs(2));
    app.tick();
    let baseline = process_use();
    let ssh_baseline = fixture.ssh_pids().len();
    let bridge_baseline = fixture.bridge_pids().len();
    let relay_baseline = fixture.relay.active();
    assert!(ssh_baseline > 0, "the app has no ssh process");
    assert!(bridge_baseline > 0, "the host has no stdio bridge");
    assert!(relay_baseline > 0, "the relay has no app connection");
    let mut times = UiTimes::default();
    let mut generation = app
        .remote
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.host_link())
        .unwrap()
        .generation();
    let cycles = [
        RehearsalCycle {
            name: "short-cut",
            failure: RehearsalFailure::Cut,
            duration: SHORT,
            long: false,
        },
        RehearsalCycle {
            name: "short-frozen-lost-answer",
            failure: RehearsalFailure::FreezeAfterSave,
            duration: SHORT,
            long: false,
        },
        RehearsalCycle {
            name: "long-cut",
            failure: RehearsalFailure::Cut,
            duration: LONG,
            long: true,
        },
        RehearsalCycle {
            name: "long-frozen",
            failure: RehearsalFailure::Freeze,
            duration: LONG,
            long: true,
        },
    ];
    let rehearsed = Instant::now();
    // Keep both short interruptions in each isolated run. By default also
    // exercise both long outages in sequence on the very same workspace.
    let selected = std::env::var("ROBOTOU_TEST_LONG_OUTAGE").ok();
    assert!(matches!(
        selected.as_deref(),
        None | Some("long-cut" | "long-frozen")
    ));
    let mut completed = 0;
    for cycle in cycles {
        if cycle.long && selected.as_deref().is_some_and(|name| name != cycle.name) {
            continue;
        }
        let saved = format!("{}-saved\n", cycle.name);
        let unsaved = format!("{}-unsaved\n", cycle.name);
        let refused_before = fixture.relay.refused_accepts();
        let frozen_before = fixture.relay.frozen_accepts();
        let outage_started = Instant::now();
        let mut frozen_probe = None;

        match cycle.failure {
            RehearsalFailure::Cut => fixture.relay.cut(),
            RehearsalFailure::Freeze => fixture.relay.freeze(),
            RehearsalFailure::FreezeAfterSave => fixture
                .relay
                .hold_server_bytes_after(fixture.project.join("notes.txt"), saved.clone()),
        }
        app.focus = crate::app::Focus::Center;
        times.key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            "editor typing",
        );
        app.execute("editor.insert_text", vec![saved.clone()])
            .unwrap();
        times.key(
            &mut app,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            "Ctrl+S",
        );
        if matches!(cycle.failure, RehearsalFailure::FreezeAfterSave) {
            wait_responsive(
                &mut app,
                &mut times,
                Duration::from_secs(20),
                "the save never reached the host before its answer was held",
                |_| {
                    std::fs::read_to_string(fixture.project.join("notes.txt"))
                        .is_ok_and(|text| text.matches(&saved).count() == 1)
                },
            );
            assert_eq!(
                app.remote.workspace.as_ref().unwrap().file_ops.busy().1,
                1,
                "the save answer was not held"
            );
            fixture.relay.freeze();
        }
        if cycle.name == "short-frozen-lost-answer" {
            app.focus = crate::app::Focus::Dock(crate::app::DockKind::Terminal);
            app.execute("term.next", Vec::new()).unwrap();
            times.key(
                &mut app,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                "terminal Ctrl+C",
            );
            times.key(
                &mut app,
                KeyEvent::new(KeyCode::Char('w'), KeyModifiers::ALT),
                "terminal close",
            );
            assert!(!app.terminal_has("outage (remote) closing"));
            app.focus = crate::app::Focus::Center;
        }
        if matches!(
            cycle.failure,
            RehearsalFailure::Freeze | RehearsalFailure::FreezeAfterSave
        ) {
            frozen_probe = std::net::TcpStream::connect(("127.0.0.1", fixture.relay.port())).ok();
        }
        app.execute("editor.insert_text", vec![unsaved.clone()])
            .unwrap();
        let local_text = app.current_text(&notes).unwrap();
        let mut seen = OutageSeen::default();
        let mut observed_at = Instant::now();
        while outage_started.elapsed() < cycle.duration {
            times.exercise(&mut app);
            if observed_at.elapsed() >= Duration::from_millis(200) {
                observe_outage(&mut app, &mut seen);
                observed_at = Instant::now();
            }
            assert!(
                app.remote.workspace.is_some(),
                "{} closed the workspace",
                cycle.name
            );
            assert!(is_open(&app, &notes), "{} closed notes.txt", cycle.name);
            assert_eq!(
                app.current_text(&notes).as_deref(),
                Some(local_text.as_str()),
                "{} changed the open text",
                cycle.name
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(frozen_probe);
        if matches!(cycle.failure, RehearsalFailure::FreezeAfterSave) {
            // End the frozen address while refusing replacements, so the successful write's
            // answer is certainly lost before a new connection can report it.
            fixture.relay.cut();
        } else {
            fixture.relay.refuse_new();
        }
        wait_responsive(
            &mut app,
            &mut times,
            Duration::from_secs(30),
            "the outage was not shown",
            |app| {
                observe_outage(app, &mut seen);
                seen.status
            },
        );
        assert!(
            seen.status,
            "{} was not shown: {}",
            cycle.name, seen.last_status
        );
        if cycle.long {
            let connection = app.remote.connection.as_ref().unwrap();
            assert!(
                connection.retrying_slowly()
                    || matches!(connection.state(), ConnectionState::Connecting),
                "{} did not keep trying after the quick retries: {}",
                cycle.name,
                status_line(&mut app)
            );
            let terminal = app.panes[&app.docks.terminal]
                .recent_output_in("outage (remote)", 200)
                .unwrap_or_default();
            assert!(
                terminal.contains("gave up after"),
                "{} did not run every terminal retry: {terminal}",
                cycle.name
            );
        }
        match cycle.failure {
            RehearsalFailure::Cut => assert!(
                fixture.relay.refused_accepts() > refused_before,
                "new connections were not refused"
            ),
            RehearsalFailure::Freeze | RehearsalFailure::FreezeAfterSave => assert!(
                fixture.relay.frozen_accepts() > frozen_before,
                "new connections were not accepted and frozen"
            ),
        }
        let host_during = std::fs::read_to_string(fixture.project.join("notes.txt")).unwrap();
        let expected_during =
            usize::from(matches!(cycle.failure, RehearsalFailure::FreezeAfterSave));
        assert_eq!(
            host_during.matches(&saved).count(),
            expected_during,
            "{} saved an unexpected number of times during the outage",
            cycle.name
        );
        assert!(!host_during.contains(&unsaved));

        fixture.relay.mend();
        let recovery_started = Instant::now();
        let terminal_answer = format!("shell-{}-kept42", cycle.name);
        let mut last_terminal_try = Instant::now() - Duration::from_secs(2);
        let mut forward_ok = false;
        wait_responsive(
            &mut app,
            &mut times,
            Duration::from_secs(120),
            "the workspace did not recover",
            |app| {
                let connected = app.remote.connection.as_ref().is_some_and(|connection| {
                    matches!(connection.state(), ConnectionState::Connected(_))
                });
                let next_generation = app
                    .remote
                    .workspace
                    .as_ref()
                    .and_then(|workspace| workspace.host_link())
                    .map_or(0, |link| link.generation());
                if connected
                    && next_generation > generation
                    && last_terminal_try.elapsed() >= Duration::from_secs(1)
                {
                    let _ = app.execute(
                        "term.run",
                        vec![format!("echo shell-{}-$ROBOTOU_OUTAGE_TOKEN", cycle.name)],
                    );
                    app.focus = crate::app::Focus::Center;
                    last_terminal_try = Instant::now();
                }
                if connected && next_generation > generation && !forward_ok {
                    forward_ok =
                        short_banner(forward_port).is_some_and(|banner| banner.starts_with("SSH-"));
                }
                let host =
                    std::fs::read_to_string(fixture.project.join("notes.txt")).unwrap_or_default();
                let terminal = app.panes[&app.docks.terminal]
                    .recent_output_in("outage (remote)", 300)
                    .unwrap_or_default();
                connected
                    && next_generation > generation
                    && files_idle(app)
                    && state_of(app, "notes.txt") == Some(crate::remote_files::CopyState::OnHost)
                    && host.matches(&saved).count() == 1
                    && terminal.contains(&terminal_answer)
                    && terminal.contains("shell-before-kept42")
                    && forward_ok
            },
        );
        generation = app
            .remote
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.host_link())
            .unwrap()
            .generation();
        assert_eq!(
            app.current_text(&notes).as_deref(),
            Some(local_text.as_str()),
            "{} lost unsaved text while reconnecting",
            cycle.name
        );
        let host = std::fs::read_to_string(fixture.project.join("notes.txt")).unwrap();
        assert_eq!(host.matches(&saved).count(), 1, "{host}");
        assert!(
            !host.contains(&unsaved),
            "unsaved text reached the host: {host}"
        );

        app.execute("editor.save", Vec::new()).unwrap();
        wait_responsive(
            &mut app,
            &mut times,
            Duration::from_secs(30),
            "the text kept unsaved did not save after recovery",
            |app| {
                files_idle(app)
                    && std::fs::read_to_string(fixture.project.join("notes.txt"))
                        .is_ok_and(|text| text.matches(&unsaved).count() == 1)
            },
        );
        let resources = resource_use_returns(
            &mut app,
            &fixture,
            baseline,
            ssh_baseline,
            bridge_baseline,
            relay_baseline,
            &mut times,
        );
        completed += 1;
        eprintln!(
            "outage rehearsal {}: outage {:.1?}, recovery {:.1?}; fds {} -> {}, threads {} -> {}, ssh {} -> {}, bridges {} -> {}, relay {} -> {}",
            cycle.name,
            outage_started.elapsed().saturating_sub(recovery_started.elapsed()),
            recovery_started.elapsed(),
            baseline.0,
            resources.0,
            baseline.1,
            resources.1,
            ssh_baseline,
            fixture.ssh_pids().len(),
            bridge_baseline,
            fixture.bridge_pids().len(),
            relay_baseline,
            fixture.relay.active()
        );
    }

    // The address changes, as when a VPN reconnects: the old connections go silent and are
    // never closed, new ones work at once. The app finds out by itself (ssh's keepalives), and
    // the save made meanwhile, the terminal and the forward come back on the new address.
    let moved_saved = "moved-address-saved\n";
    let moved_at = Instant::now();
    fixture.relay.move_address();
    app.focus = crate::app::Focus::Center;
    app.execute("editor.insert_text", vec![moved_saved.into()])
        .unwrap();
    times.key(
        &mut app,
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
        "Ctrl+S",
    );
    let mut last_terminal_try = Instant::now() - Duration::from_secs(2);
    let mut forward_ok = false;
    wait_responsive(
        &mut app,
        &mut times,
        Duration::from_secs(180),
        "the workspace did not move to the new address",
        |app| {
            let connected = app.remote.connection.as_ref().is_some_and(|connection| {
                matches!(connection.state(), ConnectionState::Connected(_))
            });
            let moved = app
                .remote
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.host_link())
                .is_some_and(|link| link.generation() > generation);
            if connected && moved && last_terminal_try.elapsed() >= Duration::from_secs(1) {
                let _ = app.execute(
                    "term.run",
                    vec!["echo shell-moved-$ROBOTOU_OUTAGE_TOKEN".into()],
                );
                app.focus = crate::app::Focus::Center;
                last_terminal_try = Instant::now();
            }
            if connected && moved && !forward_ok {
                forward_ok =
                    short_banner(forward_port).is_some_and(|banner| banner.starts_with("SSH-"));
            }
            let host =
                std::fs::read_to_string(fixture.project.join("notes.txt")).unwrap_or_default();
            let terminal = app.panes[&app.docks.terminal]
                .recent_output_in("outage (remote)", 300)
                .unwrap_or_default();
            connected
                && moved
                && files_idle(app)
                && host.matches(moved_saved).count() == 1
                && terminal.contains("shell-moved-kept42")
                && forward_ok
        },
    );
    let moved_took = moved_at.elapsed();
    // The app let go of the silent connections by itself: their `ssh` processes ended, though
    // the host never closed them.
    let ssh_ended = Instant::now() + Duration::from_secs(60);
    while fixture.ssh_pids().len() > ssh_baseline {
        assert!(
            Instant::now() < ssh_ended,
            "the ssh processes of the old address did not end: {} -> {}",
            ssh_baseline,
            fixture.ssh_pids().len()
        );
        times.exercise(&mut app);
        std::thread::sleep(Duration::from_millis(50));
    }
    let bridges_left = fixture.bridge_pids().len();
    fixture.relay.end_silent();
    let resources = resource_use_returns(
        &mut app,
        &fixture,
        baseline,
        ssh_baseline,
        bridge_baseline,
        relay_baseline,
        &mut times,
    );
    eprintln!(
        "outage rehearsal moved-address: recovered in {moved_took:.1?}; host bridges before the host gave up {bridges_left}; fds {} -> {}, threads {} -> {}, ssh {} -> {}, bridges {} -> {}",
        baseline.0,
        resources.0,
        baseline.1,
        resources.1,
        ssh_baseline,
        fixture.ssh_pids().len(),
        bridge_baseline,
        fixture.bridge_pids().len(),
    );

    let final_use = process_use();
    let final_ssh = fixture.ssh_pids().len();
    let final_bridges = fixture.bridge_pids().len();
    assert!(final_use.0 <= baseline.0, "file descriptors grew");
    assert!(final_use.1 <= baseline.1, "threads grew");
    assert!(final_ssh <= ssh_baseline, "ssh processes grew");
    assert!(final_bridges <= bridge_baseline, "stdio bridges grew");
    fixture.relay.freeze();
    app.focus = crate::app::Focus::Center;
    // Quitting may wait a moment for the host to end its terminals, but not for the outage.
    let quitting = Instant::now();
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
    press(&mut app, KeyCode::Char('y'));
    let quit_took = quitting.elapsed();
    assert!(app.quit);
    assert!(
        quit_took < Duration::from_secs(5),
        "Alt+Q blocked for {quit_took:?}"
    );
    fixture.relay.cut();
    fixture.relay.mend();
    eprintln!(
        "outage rehearsal: {completed} cycles and a moved address in {:.1?}; max app.tick {:?} over {} ticks; max key {:?} ({}) over {} real keys; quit {quit_took:?}; fds {} -> {}, threads {} -> {}, ssh {} -> {}, bridges {} -> {}",
        rehearsed.elapsed(),
        times.tick,
        times.ticks,
        times.key,
        times.key_name,
        times.keys,
        baseline.0,
        final_use.0,
        baseline.1,
        final_use.1,
        ssh_baseline,
        final_ssh,
        bridge_baseline,
        final_bridges
    );
    drop(app);
}

/// The M7.5 gate on a real host: a remote workspace keeps working through a real outage. Every
/// `ssh` the app runs uses a config made here (`ssh -F`) whose host alias connects through
/// `nc`, unless a flag file exists: then the connection is refused, as on a dropped network.
/// The outage itself is the flag plus ending the proxies of this config's `ssh` processes (and
/// only those), so each `ssh` loses its connection as on a dropped network.
/// Host keys are checked as usual. Checks: a profile forward reaches the host's sshd; during the
/// outage a save is kept and queued and the forward waits; when the host is back the forward
/// is up again, the queued save reaches the host and the language server is started again; an
/// edit queued before quitting is sent when the app opens the workspace again; a file changed
/// on the host is not overwritten, and `remote diff` shows both sides.
/// Needs `ROBOTOU_TEST_SSH_HOST=user@address` (port 22), `nc`, and rust-analyzer on the host;
/// the project is `~/robotou-remote-test/m7-5-gate`, made and removed here.
#[cfg(unix)]
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST, nc, and rust-analyzer on the host"]
fn offline_forwarding_and_language_servers_survive_an_outage_on_a_real_host() {
    use robotou_lsp::ServerState;
    use robotou_remote::forward::ForwardState;
    use robotou_remote::ConnectionState;

    let host = std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST");
    let home = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home}/robotou-remote-test/m7-5-gate");
    let lib_on_host = format!("{root}/src/lib.rs");
    on_host(
        &host,
        &format!(
            "rm -rf '{root}' && mkdir -p '{home}/robotou-remote-test' && \
             \"$HOME/.cargo/bin/cargo\" new -q --lib --vcs none '{root}'"
        ),
    );

    let link = FlakyLink::new("gate", &host);
    let outage = || link.cut();
    let ssh = link.ssh.clone();
    let port = free_port();
    let cache = scratch("gate-cache");
    let local = scratch("gate-local");
    let new_app = || {
        let mut app = App::new_with_root(&local);
        app.lsp = robotou_lsp::LspManager::new(robotou_lsp::LspConfig::defaults(), local.clone());
        app.remote.ssh = ssh.clone();
        app.remote.transport = Arc::new(ssh.clone());
        app.remote.open_files = crate::remote::open_on_server;
        // The real server, over the test host\'s ssh.
        app.remote.linker = None;
        app.remote.cache_base = Some(cache.clone());
        app.remote.hosts = robotou_remote::hosts::profiles_from_toml(&format!(
            "[[remote.hosts]]\nid = 'gate'\ndestination = 'gate-host'\nroot = '{root}'\n\
             forwards = ['{port}:localhost:22']\n"
        ))
        .unwrap();
        app
    };
    let forward_up = |app: &mut App| {
        app.remote
            .forwards
            .first()
            .is_some_and(|f| *f.state() == ForwardState::Up)
    };
    let lsp_running = |app: &mut App, root: &std::path::Path| {
        app.lsp
            .status()
            .iter()
            .any(|s| s.root == root && s.state == ServerState::Running)
    };
    let unreachable = |app: &mut App| {
        app.remote
            .connection
            .as_ref()
            .is_some_and(|c| matches!(c.state(), ConnectionState::Unreachable(_)))
    };
    let save = |app: &mut App, text: &str| {
        app.execute("editor.insert_text", vec![text.into()])
            .unwrap();
        app.execute("editor.save", Vec::new()).unwrap();
        settle_files(app);
    };

    // a. Open: the profile's forward reaches the host's sshd, the language server runs on the
    //    host, and a save reaches the host.
    let mut app = new_app();
    app.execute("remote.open", vec!["gate".into()]).unwrap();
    wait_for(&mut app, 30, "the workspace never opened", |app| {
        app.remote.workspace.is_some()
    });
    let cache_root = app.files_root();
    let lib = cache_root.join("src").join("lib.rs");
    app.open_file(lib.clone());
    editor_text(&mut app, &lib);
    wait_for(&mut app, 30, "the forward never came up", forward_up);
    let banner_before = banner(port);
    wait_for(&mut app, 180, "the language server never ran", |app| {
        lsp_running(app, &cache_root)
    });
    save(&mut app, "// a: before\n");
    let host_a = on_host(&host, &format!("cat '{lib_on_host}'"));

    // b. Outage: the save is kept here and queued; the forward waits; the server is gone.
    outage();
    save(&mut app, "// b: during the outage\n");
    wait_for(&mut app, 30, "the outage was never noticed", unreachable);
    let state_b = app
        .remote
        .workspace
        .as_ref()
        .and_then(|ws| ws.copies.entries.get("src/lib.rs"))
        .map(|e| e.state.clone());
    let status_b = status_line(&mut app);
    let host_b = on_host(&host, &format!("cat '{lib_on_host}'"));
    let mut lsp_went_down = false;
    wait_for(
        &mut app,
        30,
        "the forward never noticed the outage",
        |app| {
            lsp_went_down |= !lsp_running(app, &cache_root);
            !forward_up(app)
        },
    );
    let forward_b = app.remote.forwards[0].state().clone();
    let banner_b = banner(port);
    for _ in 0..100 {
        app.tick();
        lsp_went_down |= !lsp_running(&mut app, &cache_root);
        std::thread::sleep(Duration::from_millis(20));
    }

    // c. The host is back: the forward comes up, the queued save is sent, the server runs again.
    link.mend();
    wait_for(
        &mut app,
        90,
        "the queued save never reached the host",
        |_| on_host(&host, &format!("cat '{lib_on_host}'")).contains("// b: during the outage"),
    );
    wait_for(&mut app, 90, "the forward never came back", forward_up);
    let banner_c = banner(port);
    wait_for(
        &mut app,
        180,
        "the language server never ran again",
        |app| lsp_running(app, &cache_root),
    );
    settle_files(&mut app);
    let state_c = app
        .remote
        .workspace
        .as_ref()
        .and_then(|ws| ws.copies.entries.get("src/lib.rs"))
        .map(|e| e.state.clone());

    // d. An edit saved while the host is down, then quit; started again (still down), the
    //    workspace opens once the host is back and the edit is sent.
    outage();
    save(&mut app, "// d: queued before quitting\n");
    wait_for(
        &mut app,
        30,
        "the second outage was never noticed",
        unreachable,
    );
    app.execute("remote.close", Vec::new()).unwrap();
    drop(app);
    let mut app = new_app();
    app.execute("remote.open", vec!["gate".into()]).unwrap();
    wait_for(
        &mut app,
        30,
        "the restarted app never found the host down",
        unreachable,
    );
    let host_d_before = on_host(&host, &format!("cat '{lib_on_host}'"));
    link.mend();
    wait_for(
        &mut app,
        90,
        "the reopened workspace never sent the queued edit",
        |app| {
            app.remote.workspace.is_some()
                && on_host(&host, &format!("cat '{lib_on_host}'")).contains("// d: queued")
        },
    );
    settle_files(&mut app);

    // e. Changed on the host meanwhile: a save is refused, nothing is overwritten, and
    //    remote diff shows both sides.
    app.open_file(lib.clone());
    editor_text(&mut app, &lib);
    on_host(
        &host,
        &format!("echo '// e: on the host' >> '{lib_on_host}'"),
    );
    save(&mut app, "// e: mine\n");
    let status_e = status_line(&mut app);
    let host_e = on_host(&host, &format!("cat '{lib_on_host}'"));
    app.execute("remote.diff", Vec::new()).unwrap();
    wait_for(&mut app, 30, "the diff never opened", |app| {
        screen_text(app).contains("host ↔ yours")
    });
    // Tall enough for the whole diff of this small file.
    let diff = screen_text_sized(&mut app, 140, 120);

    app.execute("remote.close", Vec::new()).unwrap();
    drop(app);
    on_host(&host, &format!("rm -rf '{root}'"));

    assert!(
        banner_before
            .as_deref()
            .is_some_and(|b| b.starts_with("SSH-")),
        "{banner_before:?}"
    );
    assert!(host_a.starts_with("// a: before\n"), "{host_a}");
    assert!(
        matches!(state_b, Some(crate::remote_files::CopyState::Unsent { .. })),
        "{state_b:?}"
    );
    assert!(status_b.contains("1 not on host"), "{status_b}");
    assert!(!host_b.contains("// b:"), "{host_b}");
    // Through the server the forward keeps listening; its connections fail while down.
    assert_eq!(forward_b, ForwardState::Up);
    assert!(
        banner_b.is_none_or(|b| !b.starts_with("SSH-")),
        "nothing answers while down"
    );
    assert!(lsp_went_down, "the server behind the lost connection ended");
    assert!(
        banner_c.as_deref().is_some_and(|b| b.starts_with("SSH-")),
        "{banner_c:?}"
    );
    assert_eq!(state_c, Some(crate::remote_files::CopyState::OnHost));
    assert!(!host_d_before.contains("// d:"), "{host_d_before}");
    assert!(status_e.contains("NOT saved to the host"), "{status_e}");
    assert!(
        host_e.contains("// e: on the host") && !host_e.contains("// e: mine"),
        "{host_e}"
    );
    assert!(
        diff.contains("// e: on the host") && diff.contains("// e: mine"),
        "{diff}"
    );
}

#[test]
fn a_language_server_jump_into_a_file_not_fetched_fetches_it_and_lands_there() {
    let host = new_host("jump");
    let mut app = remote_workspace_app(&scratch("local-j"), &scratch("cache-j"));
    let target = app.files_root().join("src").join("main.rs");
    assert!(!target.exists());
    app.jump_to(target.clone(), robotou_core::LspPos::new(0, 3));
    assert_eq!(editor_text(&mut app, &target), "fn main() {}\n");
    assert_eq!(host.fetches.lock().unwrap().as_slice(), ["src/main.rs"]);
    wait_until(
        &mut app,
        "the cursor never moved to the definition",
        |app| {
            app.location_pane()
                .and_then(|id| app.panes[&id].location())
                .is_some_and(|(path, pos)| path == target && pos == robotou_core::LspPos::new(0, 3))
        },
    );
    // Saved sessions leave it out: it is a remote copy.
    let session = serde_json::to_string(&app.capture()).unwrap();
    assert!(!session.contains("main.rs"), "{session}");
}

#[test]
fn a_rename_touching_files_not_fetched_is_not_applied_at_all() {
    new_host("rename");
    let mut app = remote_workspace_app(&scratch("local-r"), &scratch("cache-r"));
    let opened = app.files_root().join("README.md");
    app.open_file(opened.clone());
    editor_text(&mut app, &opened);
    let not_here = app.files_root().join("src").join("main.rs");
    let edit = |path: &std::path::Path| {
        (
            path.to_path_buf(),
            vec![robotou_core::TextEditC {
                range: robotou_core::LspRange::new(
                    robotou_core::LspPos::new(0, 0),
                    robotou_core::LspPos::new(0, 0),
                ),
                text: "renamed ".into(),
            }],
        )
    };
    app.apply_workspace_edit(vec![edit(&opened), edit(&not_here)]);
    assert!(status_line(&mut app).contains("not applied"));
    assert_eq!(
        editor_text(&mut app, &opened),
        "remote readme\n",
        "no partial edit"
    );
}

/// A stand-in `ssh` for forwards: it stays up and does nothing.
#[cfg(unix)]
fn idle_ssh(name: &str) -> robotou_remote::OpenSsh {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch(&format!("fake-ssh-{name}"));
    let path = dir.join("ssh");
    std::fs::write(&path, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    robotou_remote::OpenSsh::new(robotou_remote::SshOptions {
        program: path,
        ..robotou_remote::SshOptions::default()
    })
}

#[cfg(unix)]
fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[cfg(unix)]
#[test]
fn forwards_start_list_and_stop_and_a_taken_port_is_refused() {
    let (mut app, _) = app_with(probe_ok());
    app.remote.ssh = idle_ssh("cmds");
    let port = free_port();
    app.execute("remote.forward", vec![port.to_string()])
        .unwrap();
    assert!(
        status_line(&mut app).contains("not connected"),
        "needs a connection first"
    );

    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    app.execute("remote.forward", vec![port.to_string()])
        .unwrap();
    assert_eq!(app.remote.forwards.len(), 1);
    wait_until(&mut app, "the forward never came up", |app| {
        status_line(app).contains("forwards 1/1")
    });
    app.execute("remote.forward", vec![format!("{port}:3000")])
        .unwrap();
    assert!(status_line(&mut app).contains("already forwarded"));

    // A port another program holds is reported, not taken.
    let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let taken = held.local_addr().unwrap().port();
    app.execute("remote.forward", vec![taken.to_string()])
        .unwrap();
    let line = status_line(&mut app);
    assert!(line.contains("already in use"), "{line}");
    assert_eq!(app.remote.forwards.len(), 1);

    app.execute("remote.forwards", Vec::new()).unwrap();
    assert!(status_line(&mut app).contains(&format!("127.0.0.1:{port} → localhost:{port} up")));
    app.execute("remote.unforward", vec![port.to_string()])
        .unwrap();
    assert!(app.remote.forwards.is_empty());
}

#[cfg(unix)]
#[test]
fn a_profiles_forwards_start_with_its_workspace_and_stop_on_disconnect() {
    new_host("forwards");
    let port = free_port();
    let mut app = App::new_with_root(&scratch("local-f2"));
    let (fake_app, fake) = app_with(probe_ok());
    app.remote.transport = fake;
    app.remote.ssh = idle_ssh("profile");
    app.remote.hosts = fake_app.remote.hosts.clone();
    app.remote.hosts[0].forwards = vec![port.to_string()];
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("cache-f2"));
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    assert_eq!(app.remote.forwards.len(), 1, "the approved forward started");
    assert_eq!(app.remote.forwards[0].rule.local, port);
    app.execute("ssh.disconnect", Vec::new()).unwrap();
    assert!(
        app.remote.forwards.is_empty(),
        "disconnecting stops forwards"
    );
}

struct StoppableDebugProcess {
    killed: Arc<AtomicBool>,
}

impl robotou_lsp::process::Process for StoppableDebugProcess {
    fn ended(&mut self) -> std::io::Result<bool> {
        Err(std::io::Error::other("still running"))
    }

    fn kill(&mut self) {
        self.killed.store(true, Ordering::SeqCst);
    }
}

fn stoppable_debug_client(killed: Arc<AtomicBool>) -> robotou_dap::DapClient {
    robotou_dap::DapClient::over(
        robotou_lsp::process::Started {
            stdout: Box::new(std::io::Cursor::new(Vec::<u8>::new())),
            stdin: Box::new(std::io::sink()),
            stderr: None,
            process: Box::new(StoppableDebugProcess { killed }),
        },
        None,
    )
}

#[test]
fn a_held_remote_debugger_start_is_responsive_and_uses_new_breakpoints() {
    let host = new_host("held-debug-start");
    *host.link.lock().unwrap() = Some(unreachable_link());
    let mut app = remote_workspace_app(&scratch("held-debug-local"), &scratch("held-debug-cache"));
    let copy = app.files_root().join("src/main.rs");
    app.open_file(copy.clone());
    editor_text(&mut app, &copy);
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let entered = Arc::new(AtomicBool::new(false));
    let received = Arc::new(Mutex::new(None));
    app.debug.spawn_on_host = Arc::new({
        let gate = Arc::clone(&gate);
        let entered = Arc::clone(&entered);
        let received = Arc::clone(&received);
        move |_, _, _, _, map| {
            entered.store(true, Ordering::SeqCst);
            let (ready, changed) = &*gate;
            let mut ready = ready.lock().unwrap();
            while !*ready {
                ready = changed.wait(ready).unwrap();
            }
            let (client, requests) = robotou_dap::testing::fake_adapter_mapped(map);
            *received.lock().unwrap() = Some(requests);
            Ok(client)
        }
    });

    let started = Instant::now();
    app.execute("debug.start", vec!["src/main.rs".into()])
        .unwrap();
    assert!(started.elapsed() < Duration::from_millis(100));
    while !entered.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(screen_text(&mut app).contains("starting…"));
    app.open_place(&copy, robotou_core::LspPos::new(0, 0));
    app.execute("debug.toggle_breakpoint", Vec::new()).unwrap();
    for _ in 0..5 {
        let started = Instant::now();
        app.tick();
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    wait_until(&mut app, "the held debugger did not start", |app| {
        app.debug.session.is_some()
    });
    let requests = received.lock().unwrap().clone().unwrap();
    wait_until(&mut app, "the breakpoint was not sent", |_| {
        robotou_dap::testing::commands(&requests)
            .iter()
            .any(|command| command == "setBreakpoints")
    });
    let sent = requests.lock().unwrap();
    let breakpoints = sent
        .iter()
        .find(|message| message["command"] == "setBreakpoints")
        .unwrap();
    assert_eq!(breakpoints["arguments"]["breakpoints"][0]["line"], 1);
}

#[test]
fn cancelling_a_remote_debugger_start_stops_the_late_process() {
    for action in ["stop", "second debug", "remote close", "quit"] {
        let host = new_host(&format!("cancel-debug-{}", action.replace(' ', "-")));
        *host.link.lock().unwrap() = Some(unreachable_link());
        let mut app = remote_workspace_app(
            &scratch(&format!("cancel-debug-local-{action}")),
            &scratch(&format!("cancel-debug-cache-{action}")),
        );
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let entered = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let killed = Arc::new(AtomicBool::new(false));
        app.debug.spawn_on_host = Arc::new({
            let gate = Arc::clone(&gate);
            let entered = Arc::clone(&entered);
            let calls = Arc::clone(&calls);
            let killed = Arc::clone(&killed);
            move |_, _, _, _, map| {
                if calls.fetch_add(1, Ordering::SeqCst) > 0 {
                    return Ok(robotou_dap::testing::fake_adapter_mapped(map).0);
                }
                entered.store(true, Ordering::SeqCst);
                let (ready, changed) = &*gate;
                let mut ready = ready.lock().unwrap();
                while !*ready {
                    ready = changed.wait(ready).unwrap();
                }
                Ok(stoppable_debug_client(Arc::clone(&killed)))
            }
        });
        app.execute("debug.start", vec!["src/main.rs".into()])
            .unwrap();
        while !entered.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        match action {
            "stop" => app.execute("debug.stop", Vec::new()).unwrap(),
            "second debug" => app
                .execute("debug.start", vec!["src/main.rs".into(), "again".into()])
                .unwrap(),
            "remote close" => app.execute("remote.close", Vec::new()).unwrap(),
            "quit" => confirm_quit(&mut app),
            _ => unreachable!(),
        }
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        let since = Instant::now();
        while !killed.load(Ordering::SeqCst) {
            app.tick();
            assert!(
                since.elapsed() < Duration::from_secs(5),
                "{action} left gdb running"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[test]
fn leaving_waits_for_a_pending_debugger_process_to_be_stopped() {
    for action in ["quit", "detach", "workspace switch", "stop and quit"] {
        let host = new_host(&format!("wait-debug-{}", action.replace(' ', "-")));
        *host.link.lock().unwrap() = Some(unreachable_link());
        let mut app = remote_workspace_app(
            &scratch(&format!("wait-debug-local-{action}")),
            &scratch(&format!("wait-debug-cache-{action}")),
        );
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let entered = Arc::new(AtomicBool::new(false));
        let killed = Arc::new(AtomicBool::new(false));
        app.debug.spawn_on_host = Arc::new({
            let gate = Arc::clone(&gate);
            let entered = Arc::clone(&entered);
            let killed = Arc::clone(&killed);
            move |_, _, _, _, _| {
                entered.store(true, Ordering::SeqCst);
                let (ready, changed) = &*gate;
                let mut ready = ready.lock().unwrap();
                while !*ready {
                    ready = changed.wait(ready).unwrap();
                }
                Ok(stoppable_debug_client(Arc::clone(&killed)))
            }
        });
        app.execute("debug.start", vec!["src/main.rs".into()])
            .unwrap();
        while !entered.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let release = Arc::clone(&gate);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            *release.0.lock().unwrap() = true;
            release.1.notify_all();
        });

        let started = Instant::now();
        match action {
            "quit" => confirm_quit(&mut app),
            "stop and quit" => {
                app.execute("debug.stop", Vec::new()).unwrap();
                confirm_quit(&mut app);
            }
            "detach" => app.execute("app.detach", Vec::new()).unwrap(),
            "workspace switch" => {
                let other = scratch("wait-debug-other-workspace");
                app.execute("workspace.open", vec![other.to_string_lossy().into_owned()])
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{action} waited too long"
        );
        assert!(
            killed.load(Ordering::SeqCst),
            "{action} returned before gdb was stopped"
        );
        assert!(app.quit);
    }
}

#[test]
fn quitting_a_debugger_start_that_never_answers_stays_within_the_quit_budget() {
    let host = new_host("never-answer-debug-quit");
    *host.link.lock().unwrap() = Some(unreachable_link());
    let mut app = remote_workspace_app(
        &scratch("never-answer-debug-local"),
        &scratch("never-answer-debug-cache"),
    );
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let entered = Arc::new(AtomicBool::new(false));
    let killed = Arc::new(AtomicBool::new(false));
    app.debug.spawn_on_host = Arc::new({
        let gate = Arc::clone(&gate);
        let entered = Arc::clone(&entered);
        let killed = Arc::clone(&killed);
        move |_, _, _, _, _| {
            entered.store(true, Ordering::SeqCst);
            let (ready, changed) = &*gate;
            let mut ready = ready.lock().unwrap();
            while !*ready {
                ready = changed.wait(ready).unwrap();
            }
            Ok(stoppable_debug_client(Arc::clone(&killed)))
        }
    });
    app.execute("debug.start", vec!["src/main.rs".into()])
        .unwrap();
    while !entered.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(1));
    }

    let started = Instant::now();
    confirm_quit(&mut app);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(800),
        "quit did not wait: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1_500),
        "quit waited too long: {elapsed:?}"
    );
    assert!(app.quit);

    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    let since = Instant::now();
    while !killed.load(Ordering::SeqCst) {
        assert!(since.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn cancelling_a_second_host_debug_does_not_reuse_the_host_program_locally() {
    let host = new_host("cancel-second-debug-origin");
    *host.link.lock().unwrap() = Some(unreachable_link());
    let local = scratch("cancel-second-debug-local");
    std::fs::write(local.join("program"), "local namesake").unwrap();
    let mut app = remote_workspace_app(&local, &scratch("cancel-second-debug-cache"));
    let (release, wait) = std::sync::mpsc::channel();
    let wait = Arc::new(Mutex::new(wait));
    let calls = Arc::new(AtomicUsize::new(0));
    app.debug.spawn_on_host = Arc::new({
        let wait = Arc::clone(&wait);
        let calls = Arc::clone(&calls);
        move |_, _, _, _, map| {
            if calls.fetch_add(1, Ordering::SeqCst) > 0 {
                let _ = wait.lock().unwrap().recv();
            }
            Ok(robotou_dap::testing::fake_adapter_mapped(map).0)
        }
    });
    app.execute("debug.start", vec!["program".into()]).unwrap();
    wait_until(&mut app, "the first debugger did not start", |app| {
        app.debug.session.is_some()
    });
    app.execute("debug.start", vec!["other-program".into()])
        .unwrap();
    app.execute("debug.stop", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none());
    let _ = release.send(());

    app.debug.spawn = |_, _, _| panic!("the old host program was started on this machine");
    app.execute("debug.continue", Vec::new()).unwrap();
}

#[test]
fn in_a_remote_workspace_gdb_runs_on_the_host_with_host_paths() {
    let host = new_host("debug");
    *host.link.lock().unwrap() = Some(unreachable_link());
    let local = scratch("local-dbg");
    let mut app = remote_workspace_app(&local, &scratch("cache-dbg"));
    app.debug.spawn = |_, _, _| panic!("not started here");
    let spawned = Arc::new(Mutex::new(None));
    let record = Arc::clone(&spawned);
    app.debug.spawn_on_host = Arc::new(move |_, argv, root, windows, map| {
        assert_eq!((root, windows), ("/home/deb/p", false));
        let (client, received) = robotou_dap::testing::fake_adapter_mapped(map);
        *record.lock().unwrap() = Some((argv.to_vec(), received));
        Ok(client)
    });
    let copy = app.files_root().join("src").join("main.rs");
    app.open_file(copy.clone());
    editor_text(&mut app, &copy);
    app.execute("debug.toggle_breakpoint", Vec::new()).unwrap();
    // The fake adapter runs the file it is given: the copy, as the host knows it.
    app.execute("debug.start", vec!["src/main.rs".into()])
        .unwrap();
    wait_until(&mut app, "never paused", |app| {
        app.debug
            .session
            .as_ref()
            .and_then(|s| s.current_location().map(|(p, l)| (p.to_path_buf(), l)))
            == Some((copy.clone(), 1))
    });
    // Through the host's server, as an argument vector: no shell line.
    let (argv, received) = spawned.lock().unwrap().take().unwrap();
    assert_eq!(argv, ["gdb", "-q", "-i", "dap"]);
    let sent = received.lock().unwrap().clone();
    let launch = sent.iter().find(|m| m["command"] == "launch").unwrap();
    assert_eq!(launch["arguments"]["program"], "/home/deb/p/src/main.rs");
    assert_eq!(launch["arguments"]["cwd"], "/home/deb/p");
    let breakpoints = sent
        .iter()
        .find(|m| m["command"] == "setBreakpoints")
        .unwrap();
    assert_eq!(
        breakpoints["arguments"]["source"]["path"],
        "/home/deb/p/src/main.rs"
    );

    // Once its editor lets go, closing the workspace stops the session on the host, and F5 does
    // not start the host's program here.
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.debug.session.as_ref().is_some_and(|s| s.ended()));
    app.execute("debug.continue", Vec::new()).unwrap();
    assert!(app
        .status
        .as_ref()
        .is_some_and(|(s, _)| s.starts_with("usage: debug")));
}

/// Debugging in a remote workspace on a real host (M7.7): gdb runs on the host behind ssh,
/// breakpoints set in the cached copies reach it as host paths, and its places come back as
/// cache paths. Stepping into a function of a file never opened fetches that file and shows the
/// paused line there. Needs `ROBOTOU_TEST_SSH_HOST` with gdb 14+ and rustc (`~/.cargo/bin`) on
/// the host; the project is `~/robotou-remote-test/m7-7-debug`, made and removed here.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST with gdb 14+ and rustc on the host"]
fn remote_debugging_on_a_real_host() {
    let host = std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST");
    let home = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home}/robotou-remote-test/m7-7-debug");
    on_host(
        &host,
        &format!(
            "rm -rf '{root}' && mkdir -p '{root}/src' && cd '{root}' && \
             printf 'mod other;\\n\\nfn main() {{\\n    let x = 2;\\n    let y = other::add(x, 3);\\n    println!(\"sum is {{y}}\");\\n}}\\n' > src/main.rs && \
             printf 'pub fn add(a: u32, b: u32) -> u32 {{\\n    let sum = a + b;\\n    sum\\n}}\\n' > src/other.rs && \
             \"$HOME/.cargo/bin/rustc\" -g -o prog src/main.rs"
        ),
    );
    let local = scratch("debug-local");
    let mut app = App::new_with_root(&local);
    app.remote.transport = Arc::new(robotou_remote::OpenSsh::default());
    app.remote.open_files = crate::remote::open_on_server;
    // The real server, over the test host\'s ssh.
    app.remote.linker = None;
    app.remote.cache_base = Some(scratch("debug-cache"));
    app.remote.hosts = robotou_remote::hosts::profiles_from_toml(&format!(
        "[[remote.hosts]]\nid = 'dbg'\ndestination = '{host}'\nroot = '{root}'\n"
    ))
    .unwrap();
    app.debug.spawn = |_, _, _| panic!("not started here");
    app.execute("remote.open", vec!["dbg".into()]).unwrap();
    wait_until(&mut app, "the workspace never opened", |app| {
        app.tick();
        app.remote.workspace.is_some()
    });
    let main = app.files_root().join("src").join("main.rs");
    let other = app.files_root().join("src").join("other.rs");
    app.open_file(main.clone());
    editor_text(&mut app, &main);
    app.open_place(&main, robotou_core::LspPos::new(4, 0));
    app.execute("debug.toggle_breakpoint", Vec::new()).unwrap();
    app.execute("debug.start", vec!["prog".into()]).unwrap();

    let paused = |app: &App| {
        app.debug
            .session
            .as_ref()
            .and_then(|s| s.current_location().map(|(p, l)| (p.to_path_buf(), l)))
    };
    let wait_long = |app: &mut App, what: &str, done: &dyn Fn(&App) -> bool| {
        let start = Instant::now();
        while !done(app) {
            assert!(
                start.elapsed() < Duration::from_secs(90),
                "{what}: {:?}; output: {:?}",
                app.debug.session.as_ref().map(|s| s.state().clone()),
                app.debug.session.as_ref().map(|s| s.output().to_vec())
            );
            app.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait_long(&mut app, "never paused in main", &|app| {
        paused(app) == Some((main.clone(), 5))
    });
    let at_main = screen_text_sized(&mut app, 160, 48);
    assert!(!other.exists(), "other.rs is not fetched yet");

    // Into `other::add`, in a file never opened: it is fetched and shown at the paused line.
    app.execute("debug.step_in", Vec::new()).unwrap();
    wait_long(&mut app, "never stepped into other.rs", &|app| {
        paused(app).is_some_and(|(p, _)| p == other)
            && app
                .panes
                .values()
                .any(|p| p.open_file_text(&other).is_some())
    });
    let wait_var = |app: &mut App| {
        let start = Instant::now();
        loop {
            let found = app.debug.session.as_ref().and_then(|s| {
                s.scopes()
                    .iter()
                    .flat_map(|sc| &sc.rows)
                    .find(|r| r.name == "a")
                    .map(|r| r.value.clone())
            });
            if found.is_some() || start.elapsed() > Duration::from_secs(30) {
                return found;
            }
            app.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let a = wait_var(&mut app);
    let at_other = screen_text_sized(&mut app, 160, 48);
    let other_line = paused(&app).map(|(_, l)| l);

    app.execute("debug.continue", Vec::new()).unwrap();
    wait_long(&mut app, "never ended", &|app| {
        app.debug.session.as_ref().is_some_and(|s| s.ended())
    });
    let session = app.debug.session.as_ref().unwrap();
    let ended = session.state().clone();
    let output = session.output().to_vec();

    app.execute("remote.close", Vec::new()).unwrap();
    drop(app);
    // Processes named exactly `gdb` running the adapter (a pattern over whole command lines
    // would also match shells that mention it). Ending happens in the background, so give it a
    // moment.
    let start = Instant::now();
    let left = loop {
        let left: String = on_host(&host, "pgrep -ax gdb || true")
            .lines()
            .filter(|l| l.contains("-i dap"))
            .collect::<Vec<_>>()
            .join("\n");
        if left.trim().is_empty() || start.elapsed() > Duration::from_secs(10) {
            break left;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    on_host(&host, &format!("rm -rf '{root}'"));

    assert!(
        at_main.contains("paused (breakpoint) at main.rs:5"),
        "{at_main}"
    );
    assert!(
        at_main
            .lines()
            .any(|l| l.contains('▶') && l.contains("let y = other::add(x, 3);")),
        "{at_main}"
    );
    assert_eq!(other_line, Some(2), "{at_other}");
    assert!(
        at_other
            .lines()
            .any(|l| l.contains('▶') && l.contains("let sum = a + b;")),
        "{at_other}"
    );
    assert_eq!(a.as_deref(), Some("2"));
    assert_eq!(
        ended,
        robotou_dap::SessionState::Ended("the program exited with code 0".into())
    );
    assert!(output.iter().any(|l| l.contains("sum is 5")), "{output:?}");
    assert!(left.trim().is_empty(), "gdb left on the host: {left}");
}

/// Open file descriptors, threads and resident memory (KiB) of this process.
#[cfg(target_os = "linux")]
fn process_use() -> (usize, usize, usize) {
    let fds = std::fs::read_dir("/proc/self/fd").unwrap().count();
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    (fds, field("Threads:"), field("VmRSS:"))
}

/// Long-running check (M7.7) on a real host: a remote workspace with a forward goes through many
/// save → outage → save while down → host back cycles. Each queued save must reach the host and
/// the forward come back every time; afterwards the process's file descriptors, threads and
/// `ssh` processes must be where they were after the first cycle (no leak per reconnect, upload
/// or forward restart), and memory must not keep growing. `ROBOTOU_SOAK_CYCLES` sets the number
/// of cycles (20 by default). The project is `~/robotou-remote-test/m7-7-soak`.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST and nc; takes minutes"]
fn a_long_running_remote_workspace_does_not_leak_on_a_real_host() {
    use robotou_remote::forward::ForwardState;
    use robotou_remote::ConnectionState;

    let cycles: usize = std::env::var("ROBOTOU_SOAK_CYCLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let host = std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST");
    let home = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home}/robotou-remote-test/m7-7-soak");
    let notes_on_host = format!("{root}/notes.txt");
    on_host(
        &host,
        &format!("rm -rf '{root}' && mkdir -p '{root}' && echo start > '{notes_on_host}'"),
    );
    let link = FlakyLink::new("soak", &host);
    let port = free_port();
    let local = scratch("soak-local");
    let mut app = App::new_with_root(&local);
    app.remote.ssh = link.ssh.clone();
    app.remote.transport = Arc::new(link.ssh.clone());
    app.remote.open_files = crate::remote::open_on_server;
    // The real server, over the test host\'s ssh.
    app.remote.linker = None;
    app.remote.cache_base = Some(scratch("soak-cache"));
    app.remote.hosts = robotou_remote::hosts::profiles_from_toml(&format!(
        "[[remote.hosts]]\nid = 'soak'\ndestination = 'gate-host'\nroot = '{root}'\n\
         forwards = ['{port}:localhost:22']\n"
    ))
    .unwrap();
    let forward_up = |app: &mut App| {
        app.remote
            .forwards
            .first()
            .is_some_and(|f| *f.state() == ForwardState::Up)
    };
    let unreachable = |app: &mut App| {
        app.remote
            .connection
            .as_ref()
            .is_some_and(|c| matches!(c.state(), ConnectionState::Unreachable(_)))
    };
    let save = |app: &mut App, text: &str| {
        app.execute("editor.insert_text", vec![text.into()])
            .unwrap();
        app.execute("editor.save", Vec::new()).unwrap();
        settle_files(app);
    };
    let on_host_has = |text: &str| on_host(&host, &format!("cat '{notes_on_host}'")).contains(text);

    app.execute("remote.open", vec!["soak".into()]).unwrap();
    wait_for(&mut app, 30, "the workspace never opened", |app| {
        app.remote.workspace.is_some()
    });
    let notes = app.files_root().join("notes.txt");
    app.open_file(notes.clone());
    editor_text(&mut app, &notes);
    wait_for(&mut app, 30, "the forward never came up", forward_up);

    let started = Instant::now();
    let mut baseline = None;
    let mut ssh_baseline = 0;
    for cycle in 1..=cycles {
        save(&mut app, &format!("up {cycle}\n"));
        wait_for(&mut app, 30, "a save never reached the host", |_| {
            on_host_has(&format!("up {cycle}"))
        });
        link.cut();
        save(&mut app, &format!("down {cycle}\n"));
        wait_for(&mut app, 30, "the outage was never noticed", unreachable);
        link.mend();
        wait_for(
            &mut app,
            90,
            "the queued save never reached the host",
            |_| on_host_has(&format!("down {cycle}")),
        );
        wait_for(&mut app, 90, "the forward never came back", forward_up);
        assert!(
            banner(port).is_some_and(|b| b.starts_with("SSH-")),
            "cycle {cycle}: the forward does not carry the banner"
        );
        if cycle == 1 {
            // Let threads of the first round end, then take the baseline.
            std::thread::sleep(Duration::from_secs(2));
            app.tick();
            baseline = Some(process_use());
            ssh_baseline = link.ssh_pids().len();
        }
    }
    let elapsed = started.elapsed();
    // Threads of the last round may still be ending: give them a moment.
    let (fds0, threads0, rss0) = baseline.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let (fds, threads, rss) = loop {
        app.tick();
        let now = process_use();
        if (now.0 <= fds0 + 2 && now.1 <= threads0 + 2) || Instant::now() > deadline {
            break now;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let ssh_now = link.ssh_pids().len();
    eprintln!(
        "soak: {cycles} cycles in {:.0?}; fds {fds0} -> {fds}, threads {threads0} -> {threads}, \
         rss {rss0} KiB -> {rss} KiB, ssh processes {ssh_baseline} -> {ssh_now}",
        elapsed
    );

    app.execute("remote.close", Vec::new()).unwrap();
    drop(app);
    on_host(&host, &format!("rm -rf '{root}'"));

    assert!(fds <= fds0 + 2, "file descriptors grew: {fds0} -> {fds}");
    assert!(
        threads <= threads0 + 2,
        "threads grew: {threads0} -> {threads}"
    );
    assert!(
        ssh_now <= ssh_baseline,
        "ssh processes grew: {ssh_baseline} -> {ssh_now}"
    );
    // Memory: allocators keep some, but it must not grow with the cycles.
    assert!(
        rss < rss0 + 64 * 1024,
        "memory grew: {rss0} KiB -> {rss} KiB"
    );
}

/// Performance check (M7.7) on a real host, with generous limits: they catch something gone
/// badly wrong (a quadratic listing, a fetch per keystroke), not small changes. The timings are
/// printed for the record. On a loopback host they are robotou's own cost; a distant host adds
/// its round trips. The project is `~/robotou-remote-test/m7-7-perf`: 2000 small files in 20
/// directories and one 5 MB file.
#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST"]
fn remote_performance_on_a_real_host() {
    let host = std::env::var("ROBOTOU_TEST_SSH_HOST").expect("set ROBOTOU_TEST_SSH_HOST");
    let home = on_host(&host, "printf %s \"$HOME\"");
    let root = format!("{home}/robotou-remote-test/m7-7-perf");
    on_host(
        &host,
        &format!(
            "rm -rf '{root}' && mkdir -p '{root}' && cd '{root}' && \
             for d in $(seq 1 20); do mkdir d$d; for f in $(seq 1 100); do \
             echo \"file $f\" > d$d/f$f.txt; done; done && \
             head -c 5000000 /dev/zero | tr '\\0' 'x' | fold -w 99 > big.txt"
        ),
    );
    let mut app = App::new_with_root(&scratch("perf-local"));
    app.remote.transport = Arc::new(robotou_remote::OpenSsh::default());
    app.remote.open_files = crate::remote::open_on_server;
    // The real server, over the test host\'s ssh.
    app.remote.linker = None;
    app.remote.cache_base = Some(scratch("perf-cache"));
    app.remote.hosts = robotou_remote::hosts::profiles_from_toml(&format!(
        "[[remote.hosts]]\nid = 'perf'\ndestination = '{host}'\nroot = '{root}'\n"
    ))
    .unwrap();
    let timed = |app: &mut App, what: &str, limit: u64, done: &dyn Fn(&mut App) -> bool| {
        let start = Instant::now();
        while !done(app) {
            assert!(
                start.elapsed() < Duration::from_secs(limit),
                "{what} took over {limit}s"
            );
            app.tick();
            std::thread::sleep(Duration::from_millis(2));
        }
        start.elapsed()
    };

    app.execute("remote.open", vec!["perf".into()]).unwrap();
    let open = timed(&mut app, "opening the workspace", 15, &|app| {
        app.remote.workspace.is_some()
    });
    app.execute("goto.file", Vec::new()).unwrap();
    let listing = timed(&mut app, "listing 2000 files", 15, &|app| {
        app.palette_files.as_ref().is_some_and(|f| !f.is_loading())
    });
    let st = app.palette_files.as_ref().expect("listed");
    let listed = st.files.len();
    app.mode = Mode::Normal;

    let big = app.files_root().join("big.txt");
    app.open_file(big.clone());
    let fetch = timed(&mut app, "opening the 5 MB file", 20, &|app| {
        app.panes.values().any(|p| p.open_file_text(&big).is_some())
    });
    app.execute("editor.insert_text", vec!["edited\n".into()])
        .unwrap();
    let start = Instant::now();
    app.execute("editor.save", Vec::new()).unwrap();
    settle_files(&mut app);
    let save = start.elapsed();
    let saved = on_host(&host, &format!("head -c 7 '{root}/big.txt'"));

    // Typing in the big file: the time to draw a whole screen after each key.
    let start = Instant::now();
    for _ in 0..50 {
        app.execute("editor.insert_text", vec!["y".into()]).unwrap();
        let _ = screen_text_sized(&mut app, 160, 48);
    }
    let per_key = start.elapsed() / 50;

    app.execute("remote.close", Vec::new()).unwrap();
    drop(app);
    on_host(&host, &format!("rm -rf '{root}'"));
    eprintln!(
        "perf: open {open:.2?}; list {listed} files {listing:.2?}; open 5 MB {fetch:.2?}; \
         save 5 MB {save:.2?}; key + full redraw in 5 MB file {per_key:.2?}"
    );
    assert_eq!(listed, 2001);
    assert_eq!(saved, "edited\n");
    assert!(save < Duration::from_secs(20), "saving took {save:?}");
    assert!(
        per_key < Duration::from_millis(100),
        "a key took {per_key:?}"
    );
}

/// The local editor on a 100 000-line file: opening, and a key with a whole redraw.
#[test]
#[ignore = "timing; run on purpose"]
fn local_editor_performance_on_a_large_file() {
    let dir = scratch("perf-editor");
    let path = dir.join("big.rs");
    let text: String = (0..100_000)
        .map(|n| format!("fn f{n}(x: u32) -> u32 {{ x + {n} }} // line {n}\n"))
        .collect();
    std::fs::write(&path, text).unwrap();
    let mut app = App::new_with_root(&dir);
    let start = Instant::now();
    app.open_file(path.clone());
    editor_text(&mut app, &path);
    let open = start.elapsed();
    app.open_place(&path, robotou_core::LspPos::new(50_000, 0));
    let start = Instant::now();
    for _ in 0..100 {
        app.execute("editor.insert_text", vec!["y".into()]).unwrap();
        let _ = screen_text_sized(&mut app, 160, 48);
    }
    let per_key = start.elapsed() / 100;
    eprintln!("perf: open 100k lines {open:.2?}; key + full redraw {per_key:.2?}");
    assert!(open < Duration::from_secs(5), "opening took {open:?}");
    assert!(
        per_key < Duration::from_millis(100),
        "a key took {per_key:?}"
    );
}

/// A host whose home has `src` (with `app` and `lib`), `docs` and `.config`.
fn fake_dir_lister(
    _ssh: &robotou_remote::OpenSsh,
    _destination: &str,
) -> crate::remote_dirs::DirLister {
    Box::new(|dir: &str| {
        let names: &[&str] = match dir {
            "" | "~/" => &["src", "docs", ".config"],
            "src/" | "~/src/" => &["lib", "app"],
            _ => return Err("no such folder".into()),
        };
        Ok(names.iter().map(|n| n.to_string()).collect())
    })
}

/// The values the palette offers, once `wanted` of them have arrived.
fn suggestions_when(app: &mut App, wanted: usize) -> Vec<(String, String)> {
    let start = Instant::now();
    loop {
        let Mode::Palette(st) = &app.mode else {
            panic!("no palette: {:?}", app.mode);
        };
        if st.rows.len() >= wanted || start.elapsed() > Duration::from_secs(5) {
            return st
                .rows
                .iter()
                .map(|r| {
                    let line = match &r.action {
                        crate::palette::Action::Line(line) => line.clone(),
                        crate::palette::Action::Fill(text) => {
                            text.strip_prefix('>').unwrap_or(text).to_string()
                        }
                        other => panic!("not a value: {other:?}"),
                    };
                    (r.label.clone(), line)
                })
                .collect();
        }
        app.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn the_palette_reads_aliases_once_until_it_closes() {
    PALETTE_ALIAS_READS.store(0, Ordering::SeqCst);
    let (mut app, _) = app_with(probe_ok());
    app.remote.ssh_aliases = counted_palette_aliases;

    app.execute("cmdline.prefill", vec!["remote open ".into()])
        .unwrap();
    type_text(&mut app, "alpha");
    for _ in 0..3 {
        status_line(&mut app);
    }
    assert_eq!(PALETTE_ALIAS_READS.load(Ordering::SeqCst), 1);

    press(&mut app, KeyCode::Esc);
    app.execute("cmdline.prefill", vec!["remote open ".into()])
        .unwrap();
    assert_eq!(PALETTE_ALIAS_READS.load(Ordering::SeqCst), 2);
}

#[test]
fn a_complete_remote_folder_is_not_replaced_by_tab() {
    let (mut app, _) = app_with(probe_ok());
    app.remote.open_dir_lister = fake_dir_lister;
    app.execute("cmdline.prefill", vec!["remote open dev src/".to_string()])
        .unwrap();
    assert_eq!(suggestions_when(&mut app, 2).len(), 2);
    press(&mut app, KeyCode::Tab);
    assert_eq!(cmdline_text(&app), "remote open dev src/");
}

#[test]
fn remote_open_completes_hosts_then_folders_on_the_host() {
    let (mut app, _) = app_with(probe_ok());
    app.remote.open_dir_lister = fake_dir_lister;
    app.execute("cmdline.prefill", vec!["remote open ".into()])
        .unwrap();
    type_text(&mut app, "d");
    assert_eq!(
        suggestions_when(&mut app, 1),
        [("dev".to_string(), "remote open dev ".to_string())]
    );
    press(&mut app, KeyCode::Tab);
    assert_eq!(cmdline_text(&app), "remote open dev ");
    // The home folder's folders, hidden ones left out until a `.` is typed.
    let all = suggestions_when(&mut app, 2);
    let labels: Vec<&str> = all.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(labels, ["docs/", "src/"]);
    type_text(&mut app, "s");
    assert_eq!(suggestions_when(&mut app, 1)[0].0, "src/");
    press(&mut app, KeyCode::Tab);
    assert_eq!(cmdline_text(&app), "remote open dev src/");
    let inner = suggestions_when(&mut app, 2);
    press(&mut app, KeyCode::Tab);
    assert_eq!(
        cmdline_text(&app),
        "remote open dev src/",
        "a second Tab does not enter an unchosen child"
    );
    assert_eq!(
        inner,
        [
            (
                "src/app/".to_string(),
                "remote open dev src/app/".to_string()
            ),
            (
                "src/lib/".to_string(),
                "remote open dev src/lib/".to_string()
            ),
        ]
    );
    press(&mut app, KeyCode::Esc);
    app.tick();
    assert!(
        app.palette_remote_dirs.is_none(),
        "the session ends with the line"
    );
}

/// A connected server client that accepts one request and never answers it.
fn frozen_host_link() -> (
    Arc<robotou_remote::HostLink>,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    use robotou_remote::server_files::Link;
    use robotou_server::proto::{read_frame, write_frame, Frame, Kind, Welcome, VERSION};

    let (mut server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, mut server_out) = std::io::pipe().unwrap();
    let (asked, request) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        assert_eq!(
            read_frame(&mut server_in).unwrap().unwrap().kind,
            Kind::Hello
        );
        write_frame(
            &mut server_out,
            &Frame::json(
                Kind::Welcome,
                &Welcome {
                    commit: None,
                    version: VERSION,
                    server: String::new(),
                    error: None,
                    info: None,
                    can: Vec::new(),
                },
            ),
        )
        .unwrap();
        assert_eq!(
            read_frame(&mut server_in).unwrap().unwrap().kind,
            Kind::Request
        );
        let _ = asked.send(());
        let _ = held.recv();
    });
    let client = robotou_server::Client::over(client_in, client_out).unwrap();
    let opened = client.clone();
    let link = Arc::new(robotou_remote::HostLink::new(move || {
        Ok(Link::client(opened.clone()))
    }));
    link.client().unwrap();
    (link, request, release, server)
}

#[test]
fn a_quit_key_waits_only_shortly_for_a_frozen_host() {
    let host = new_host("quit-frozen-host");
    let (link, request, release, server) = frozen_host_link();
    *host.link.lock().unwrap() = Some(link);
    let mut app =
        remote_workspace_app(&scratch("quit-frozen-local"), &scratch("quit-frozen-cache"));
    app.remote
        .workspace
        .as_mut()
        .unwrap()
        .terminals
        .push("dev (remote)".into());

    let (done, waiting) = std::sync::mpsc::channel();
    let rescue = release.clone();
    let watchdog = std::thread::spawn(move || {
        if waiting.recv_timeout(Duration::from_secs(10)).is_err() {
            let _ = rescue.send(());
        }
    });
    app.focus = crate::app::Focus::Center;
    let started = Instant::now();
    app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
    assert!(crate::confirm::asked(&app).contains("Close terminals"));
    press(&mut app, KeyCode::Char('y'));
    let elapsed = started.elapsed();
    let _ = done.send(());
    request.recv_timeout(Duration::from_secs(1)).unwrap();
    let _ = release.send(());
    watchdog.join().unwrap();
    server.join().unwrap();

    assert!(app.quit);
    assert!(
        elapsed < Duration::from_secs(5),
        "quit key waited {elapsed:?}"
    );
}

/// A remote workspace with two terminals on the host (`dev (remote)` and `dev (remote) 2`).
#[cfg(unix)]
fn workspace_with_two_terminals(tag: &str) -> (App, robotou_server::Client, InProcessServer) {
    let (_link, client, run, server) = host_with_server(tag);
    let cwd = run.to_string_lossy().into_owned();
    for extra in [None, Some("2")] {
        let name = crate::remote::host_session_name("dev", "/home/deb/p", extra);
        // Kept by the server once made; the app's sub-tabs show them.
        client.attach(&name, &cwd, "sh", 24, 80).unwrap().detach();
    }
    let mut app = remote_workspace_app(
        &scratch(&format!("local-{tag}")),
        &scratch(&format!("cache-{tag}")),
    );
    app.execute("remote.terminal", Vec::new()).unwrap();
    app.execute("remote.terminal_new", vec!["2".into()])
        .unwrap();
    (app, client, server)
}

/// The names of the server's sessions.
#[cfg(unix)]
fn host_sessions_of(client: &robotou_server::Client) -> Vec<String> {
    client.list().unwrap().into_iter().map(|s| s.name).collect()
}

#[cfg(unix)]
#[test]
fn detach_leaves_the_hosts_terminals_running_and_remembers_them() {
    let (mut app, client, _server) = workspace_with_two_terminals("detach");
    app.execute("app.detach", Vec::new()).unwrap();
    assert!(app.quit && app.detached);
    assert_eq!(
        host_sessions_of(&client).len(),
        2,
        "nothing ended on the host"
    );
    let reopen = app.capture().reopen.expect("the workspace is remembered");
    assert_eq!(reopen.target, "dev");
    assert_eq!(reopen.root, "/home/deb/p");
    assert_eq!(reopen.terminals, ["", "2"]);
}

#[cfg(unix)]
#[test]
fn quit_can_cancel_or_keep_host_terminals_by_keyboard_or_mouse() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    for input in ["tab", "click", "k"] {
        let (mut app, client, _server) = workspace_with_two_terminals(&format!("quit-{input}"));
        app.execute("app.quit", Vec::new()).unwrap();
        press(&mut app, KeyCode::Enter);
        assert!(!app.quit && !app.quit_armed);
        assert_eq!(host_sessions_of(&client).len(), 2);
        app.execute("app.quit", Vec::new()).unwrap();
        let text = screen_text_sized(&mut app, 36, 18);
        for label in ["Cancel", "Keep running", "Close terminals"] {
            assert!(text.contains(label), "{text}");
        }
        match input {
            "tab" => {
                press(&mut app, KeyCode::Tab);
                press(&mut app, KeyCode::Enter);
            }
            "click" => {
                let (row, column) = text
                    .lines()
                    .enumerate()
                    .find_map(|(row, line)| {
                        let (start, _) = line.split_once("Keep running")?;
                        Some((row as u16, start.chars().count() as u16))
                    })
                    .unwrap();
                app.handle_mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                });
            }
            _ => press(&mut app, KeyCode::Char('k')),
        }
        assert!(app.quit && app.detached, "{input}: {text}");
        assert_eq!(host_sessions_of(&client).len(), 2);
        assert_eq!(app.capture().reopen.unwrap().terminals, ["", "2"]);
    }
}

#[test]
fn host_session_names_are_safe_to_type() {
    let name = crate::remote::host_session_name("me@10.0.0.2", "/srv/my.app", Some("v1.2"));
    assert!(name.starts_with("robotou-me_10_0_0_2-my_app-"), "{name}");
    assert!(name.ends_with("-v1_2"), "{name}");
    assert!(!name.contains(['.', ':']), "{name}");
}

#[test]
fn two_workspaces_on_one_host_never_share_a_terminal() {
    use crate::remote::host_session_name;
    let a = host_session_name("dev", "/home/deb/a", None);
    assert_eq!(
        a,
        host_session_name("dev", "/home/deb/a", None),
        "found again"
    );
    assert_ne!(a, host_session_name("dev", "/home/deb/b", None));
    assert_ne!(
        a,
        host_session_name("dev", "/srv/a", None),
        "same folder name"
    );
    assert_ne!(a, host_session_name("dev", "/home/deb/a", Some("2")));
    assert_ne!(a, host_session_name("prod", "/home/deb/a", None));
    assert!(host_session_name("dev", "/", None).starts_with("robotou-dev-root-"));
}

#[cfg(unix)]
#[test]
fn quit_ends_the_hosts_terminals() {
    let (mut app, client, _server) = workspace_with_two_terminals("quit-ends");
    assert_eq!(host_sessions_of(&client).len(), 2);
    confirm_quit(&mut app);
    assert!(app.quit && !app.detached);
    wait_for_no_sessions(&client);
    let reopen = app
        .capture()
        .reopen
        .expect("the workspace is still the last one");
    assert!(reopen.terminals.is_empty(), "nothing to reattach");
}

#[cfg(unix)]
#[test]
fn resuming_reattaches_the_terminals_left_on_the_host() {
    let (_link, client, run, _server) = host_with_server("resume");
    let cwd = run.to_string_lossy().into_owned();
    for extra in [None, Some("2")] {
        let name = crate::remote::host_session_name("dev", "/home/deb/p", extra);
        client.attach(&name, &cwd, "sh", 24, 80).unwrap().detach();
    }
    let mut app = App::new_with_root(&scratch("local-resume"));
    let (fake_app, fake) = app_with(probe_ok());
    app.remote.hosts = fake_app.remote.hosts.clone();
    app.remote.transport = fake;
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("cache-resume"));
    app.remote.reopen_terminals = vec!["".into(), "2".into()];
    app.remote_open_at("dev", Some("/home/deb/p".into()));
    settle(&mut app);
    assert!(app.remote.workspace.is_some());
    let terminal = app.docks.terminal;
    for name in ["dev (remote)", "dev (remote) 2"] {
        assert!(
            app.panes[&terminal].recent_output_in(name, 1).is_some(),
            "{name} not reattached"
        );
    }
    // Quit after a resume ends them on the host too.
    confirm_quit(&mut app);
    wait_for_no_sessions(&client);
}

/// Waits until the server keeps no session (an ended one goes once its shell has exited).
#[cfg(unix)]
fn wait_for_no_sessions(client: &robotou_server::Client) {
    let start = Instant::now();
    while !host_sessions_of(client).is_empty() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            host_sessions_of(client)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The SQL console's status line.
fn confirm_sql_decision(app: &mut App) {
    // Authorization stays disabled until a usable preview has actually been painted.
    assert!(screen_text(app).contains("Cancel"));
    press(app, KeyCode::Tab);
    press(app, KeyCode::Enter);
}

fn sql_status(app: &App) -> String {
    app.panes
        .values()
        .find(|p| p.kind() == robotou_core::PaneKind::Sql)
        .and_then(|p| p.status())
        .unwrap_or_default()
}

/// Makes the SQLite database `path` with the table `items(name)` holding `pen`.
fn make_database(path: &std::path::Path) {
    robotou_sql::Database::create(path).unwrap();
    let db = robotou_sql::Database::open(path, robotou_sql::OpenMode::ReadWrite).unwrap();
    let token = || Arc::new(AtomicBool::new(false));
    db.execute("CREATE TABLE items(name TEXT)", token())
        .unwrap();
    db.execute("INSERT INTO items VALUES ('pen')", token())
        .unwrap();
}

fn database_rows(path: &std::path::Path) -> usize {
    let start = Instant::now();
    loop {
        let query = "SELECT name FROM items ORDER BY name";
        // Opening reads the schema, so it can find the database locked too.
        let read = robotou_sql::Database::open(path, robotou_sql::OpenMode::ReadOnly)
            .and_then(|db| db.execute(query, Arc::new(AtomicBool::new(false))));
        match read {
            Ok(result) => return result.rows.len(),
            // The app may be committing, which takes a while on a slow disk.
            Err(e) if format!("{e:#}").contains("database is locked") => {
                assert!(start.elapsed() < Duration::from_secs(10), "{e:#}");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("{e:#}"),
        }
    }
}

#[test]
fn gate_review_closing_a_remote_workspace_cannot_drop_a_committed_sql_write() {
    let (mut app, host, copy) = committed_sql_write(
        "sql-close-committed",
        "INSERT INTO items VALUES ('NEW SAVED ROW')",
    );
    assert_eq!(database_rows(&host.root.join("shop.db")), 1);

    app.execute("remote.close", Vec::new()).unwrap();
    assert!(
        app.remote.workspace.is_some(),
        "the SQL result must be journaled before closing"
    );
    wait_until(&mut app, "SQL result was not applied", |app| {
        sql_status(app).contains("1 changes")
    });
    wait_until(&mut app, "SQL write did not reach the host", |app| {
        files_idle(app) && database_rows(&host.root.join("shop.db")) == 2
    });

    app.execute("sql.disconnect", Vec::new()).unwrap();
    app.tick();
    app.execute("pane.close", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none());
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    app.execute("sql.connect", vec!["shop.db".into()]).unwrap();
    wait_until(&mut app, "database never reopened", |app| {
        sql_status(app).starts_with("Connected")
    });
    assert_eq!(database_rows(&copy), 2);
}

#[cfg(feature = "desktop")]
#[test]
fn visual_markdown_uses_scoped_host_images_and_ignores_external_urls() {
    let (host, mut app) = test_workspace("visual-md");
    std::fs::write(host.root.join("src/photo 1.png"), "PNG").unwrap();
    std::fs::write(host.root.join("src/doc.md"), "body").unwrap();
    let path = app.files_root().join("src/doc.md");
    let refs=crate::preview::linked::document_images("![a](photo%201.png) ![b](https://invalid.example/image.png) ![c](../../outside.png) [d](other.png)");
    let images = app.editor_images(&path).unwrap()(refs);
    assert_eq!(images.len(), 1);
    assert_eq!(images["photo%201.png"], "data:image/png;base64,UE5H");
    assert!(
        host.fetches.lock().unwrap().is_empty(),
        "must not use unscoped fetch"
    );
}

#[test]
fn explicit_remote_preview_keeps_non_sqlite_db_files_in_the_editor() {
    let host = new_host("preview-db");
    std::fs::write(host.root.join("notes.db"), "ordinary text").unwrap();
    let mut app = remote_workspace_app(&scratch("local-preview-db"), &scratch("cache-preview-db"));
    let path = app.files_root().join("notes.db");
    app.execute("file.preview", vec!["notes.db".into()])
        .unwrap();
    wait_until(&mut app, "text preview never opened", |app| {
        app.panes[&app.focused_id()].preview_selection().as_ref() == Some(&path)
    });
    assert!(app.modal.is_none());
    assert_eq!(*host.fetches.lock().unwrap(), ["notes.db"]);
}

#[test]
fn sql_connect_opens_a_database_on_the_host_and_writes_go_back_to_it() {
    let host = new_host("sql");
    std::fs::create_dir_all(host.root.join("data")).unwrap();
    make_database(&host.root.join("data/shop.db"));
    let mut app = remote_workspace_app(&scratch("local-sql"), &scratch("cache-sql"));

    // A path in the workspace, as typed in the command bar: fetched, then opened.
    app.execute("sql.connect", vec!["data/shop.db".into()])
        .unwrap();
    wait_until(&mut app, "the host's database never opened", |app| {
        sql_status(app).starts_with("Connected")
    });
    assert_eq!(*host.fetches.lock().unwrap(), ["data/shop.db"]);
    let copy = app.files_root().join("data").join("shop.db");
    assert!(copy.is_file(), "the copy is in the workspace's cache");

    // A write, once writable mode is explicitly confirmed, is sent to the host.
    app.execute("sql.writable", Vec::new()).unwrap();
    confirm_sql_decision(&mut app);
    wait_until(&mut app, "writable mode never opened", |app| {
        sql_status(app).starts_with("Connected")
    });
    app.execute(
        "sql.run_text",
        vec!["INSERT INTO items VALUES ('ink')".into()],
    )
    .unwrap();
    wait_until(&mut app, "the insert never ran", |app| {
        sql_status(app).contains("1 changes")
    });
    wait_until(&mut app, "the write never reached the host", |app| {
        state_of(app, "data/shop.db") == Some(crate::remote_files::CopyState::OnHost)
            && std::fs::read(host.root.join("data/shop.db")).ok() == std::fs::read(&copy).ok()
    });
    let on_host = robotou_sql::Database::open(
        &host.root.join("data/shop.db"),
        robotou_sql::OpenMode::ReadOnly,
    )
    .unwrap();
    let rows = on_host
        .execute(
            "SELECT name FROM items ORDER BY name",
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
    assert_eq!(rows.rows.len(), 2, "{rows:?}");

    // Connecting again uses the copy that is open, rather than fetching over it.
    app.execute("sql.connect", vec!["/home/deb/p/data/shop.db".into()])
        .unwrap();
    assert_eq!(host.fetches.lock().unwrap().len(), 1);
    wait_until(&mut app, "never reconnected", |app| {
        sql_status(app).starts_with("Connected")
    });

    // A new database is made here and sent to the host once something is written to it.
    app.execute("sql.create", vec!["new.db".into()]).unwrap();
    wait_until(&mut app, "the new database never opened", |app| {
        sql_status(app).starts_with("Connected")
    });
    app.execute("sql.writable", Vec::new()).unwrap();
    confirm_sql_decision(&mut app);
    wait_until(&mut app, "writable mode never opened", |app| {
        sql_status(app).starts_with("Connected")
    });
    app.execute("sql.run_text", vec!["CREATE TABLE t(x)".into()])
        .unwrap();
    wait_until(&mut app, "the new database never reached the host", |app| {
        host.root.join("new.db").is_file()
            && state_of(app, "new.db") == Some(crate::remote_files::CopyState::OnHost)
    });
}

/// What the ports test's host says it listens on (read on a worker thread).
#[cfg(unix)]
static PORTS: Mutex<String> = Mutex::new(String::new());

#[cfg(unix)]
#[test]
fn the_ports_popup_lists_the_hosts_ports_and_forwards_and_stops_them() {
    // Held first: a free port asked for before could be given again here.
    let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let taken = held.local_addr().unwrap().port();
    let open_here = free_port();
    let (mut app, _) = app_with(probe_ok());
    {
        *PORTS.lock().unwrap() = format!(
            "LISTEN 0 511 *:{open_here} *:* users:((\"node\",pid=12,fd=20))\n\
             LISTEN 0 511 127.0.0.1:{taken} 0.0.0.0:*\n"
        );
    }
    app.remote.list_ports = |_| Ok(PORTS.lock().unwrap().clone());
    app.execute("remote.ports", Vec::new()).unwrap();
    assert!(status_line(&mut app).contains("not connected"));
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);

    app.execute("remote.ports", Vec::new()).unwrap();
    wait_until(
        &mut app,
        "the host's ports never came",
        |app| matches!(&app.mode, Mode::Ports(st) if !st.listening.is_empty()),
    );
    let rows = |app: &App| match &app.mode {
        Mode::Ports(st) => crate::ports::rows(st, &app.forward_rows()),
        _ => panic!("the popup closed"),
    };
    let listed = rows(&app);
    assert_eq!(listed.len(), 2, "{listed:?}");
    assert!(listed.iter().any(|(label, _)| label.contains("node")));

    // Enter asks for the port here; one in use is refused, and another can be typed. Then the
    // list is back and shows the forward first.
    let first = listed
        .iter()
        .position(|(label, _)| label.contains("node"))
        .unwrap();
    for _ in 0..first {
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.remote.forwards.is_empty(), "asked first");
    type_text(&mut app, &taken.to_string());
    press(&mut app, KeyCode::Enter);
    assert!(app.remote.forwards.is_empty());
    let Mode::Ports(st) = &app.mode else {
        panic!("the popup closed")
    };
    let said = st.choosing.as_ref().expect("still asking").rows();
    assert!(said.last().unwrap().contains("already in use"), "{said:?}");
    // Keep this port through Enter; finding then reopening one races parallel tests.
    let chosen = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let chosen_port = chosen.local_addr().unwrap().port();
    type_text(&mut app, &chosen_port.to_string());
    let Mode::Ports(st) = &mut app.mode else {
        panic!("the popup closed")
    };
    st.choosing
        .as_mut()
        .expect("still asking")
        .use_listener(chosen);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.remote.forwards.len(), 1);
    assert_eq!(app.remote.forwards[0].rule.local, chosen_port);
    assert_eq!(app.remote.forwards[0].rule.remote, open_here);
    let after = rows(&app);
    assert!(after[0].0.starts_with("⇄ "), "{after:?}");
    // The highlight followed it, so Enter again stops it.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.remote.forwards.is_empty());
    // A typed rule whose port is in use asks for another; Esc goes back to the list.
    type_text(&mut app, &format!("{taken}:{open_here}"));
    press(&mut app, KeyCode::Enter);
    assert!(app.remote.forwards.is_empty());
    assert!(matches!(&app.mode, Mode::Ports(st) if st.choosing.is_some()));
    press(&mut app, KeyCode::Esc);
    assert!(matches!(&app.mode, Mode::Ports(st) if st.choosing.is_none()));
    drop(held);
}

#[test]
fn a_database_on_the_host_opens_from_the_files_tree_and_from_the_sql_form() {
    let host = new_host("sql-open");
    make_database(&host.root.join("shop.db"));
    make_database(&host.root.join("other.sqlite"));
    let mut app = remote_workspace_app(&scratch("local-sqlo"), &scratch("cache-sqlo"));

    // Opened from the files tree (or go to file): to a SQL console, not the editor.
    let copy = app.files_root().join("shop.db");
    app.open_file(copy.clone());
    wait_until(&mut app, "the tree's database never opened", |app| {
        sql_status(app).starts_with("Connected")
    });
    assert!(copy.is_file());
    assert!(
        !app.panes
            .values()
            .any(|p| p.open_file_text(&copy).is_some()),
        "not in the editor"
    );

    // The console's form, with the path as seen on the host's workspace.
    app.execute("sql.new_connection", Vec::new()).unwrap();
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    for c in "other.sqlite".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    wait_until(
        &mut app,
        "the form's database never came from the host",
        |app| {
            app.files_root().join("other.sqlite").is_file()
                && sql_status(app).starts_with("Connected")
        },
    );
    assert!(host
        .fetches
        .lock()
        .unwrap()
        .contains(&"other.sqlite".to_string()));
}

#[test]
fn ending_a_shown_host_session_drains_slow_accepted_input_before_killing() {
    use robotou_core::Pane;
    use robotou_remote::server_files::Link;
    use robotou_server::proto::{
        read_frame, write_frame, Closed, Frame, Kind, Op, Opened, Reply, Request, Welcome, VERSION,
        WINDOW,
    };

    let (mut input, client_out) = std::io::pipe().unwrap();
    let (client_in, output) = std::io::pipe().unwrap();
    let output = Arc::new(Mutex::new(output));
    let (full, window_full) = std::sync::mpsc::channel();
    let (resume, resume_credit) = std::sync::mpsc::channel();
    let (killed, kill_seen) = std::sync::mpsc::channel();
    let credit_out = Arc::clone(&output);
    let credit = std::thread::spawn(move || {
        resume_credit.recv().unwrap();
        write_frame(
            &mut *credit_out.lock().unwrap(),
            &Frame::credit(106, 3 * 1024 * 1024),
        )
        .unwrap();
    });
    let server = std::thread::spawn(move || {
        assert_eq!(read_frame(&mut input).unwrap().unwrap().kind, Kind::Hello);
        write_frame(
            &mut *output.lock().unwrap(),
            &Frame::json(
                Kind::Welcome,
                &Welcome {
                    commit: None,
                    version: VERSION,
                    server: String::new(),
                    error: None,
                    info: None,
                    can: Vec::new(),
                },
            ),
        )
        .unwrap();
        let mut received = 0;
        while let Some(frame) = read_frame(&mut input).unwrap() {
            match frame.kind {
                Kind::Request => {
                    let request: Request = frame.parse().unwrap();
                    match request.op {
                        Op::Attach { .. } => write_frame(
                            &mut *output.lock().unwrap(),
                            &Frame::json(
                                Kind::Reply,
                                &Reply::ok(
                                    request.id,
                                    Opened {
                                        channel: 106,
                                        attachment: None,
                                        foreign_sequence: 0,
                                        foreign_count: 0,
                                        created: true,
                                        snapshot_bytes: None,
                                        integration: None,
                                    },
                                ),
                            ),
                        )
                        .unwrap(),
                        Op::Kill { .. } => {
                            write_frame(
                                &mut *output.lock().unwrap(),
                                &Frame::json(Kind::Reply, &Reply::ok(request.id, ())),
                            )
                            .unwrap();
                            write_frame(
                                &mut *output.lock().unwrap(),
                                &Frame::close(
                                    106,
                                    &Closed {
                                        code: Some(0),
                                        ..Closed::default()
                                    },
                                ),
                            )
                            .unwrap();
                            killed.send(received).unwrap();
                            break;
                        }
                        _ => {
                            write_frame(
                                &mut *output.lock().unwrap(),
                                &Frame::json(
                                    Kind::Reply,
                                    &Reply::error(request.id, "unsupported", "not needed"),
                                ),
                            )
                            .unwrap();
                        }
                    }
                }
                Kind::Data => {
                    received += frame.channel().unwrap().1.len();
                    if received == WINDOW as usize {
                        full.send(()).unwrap();
                    }
                }
                _ => {}
            }
        }
    });
    let client = robotou_server::Client::over(client_in, client_out).unwrap();
    let opened = client.clone();
    let link = Arc::new(robotou_remote::HostLink::new(move || {
        Ok(Link::client(opened.clone()))
    }));
    link.client().unwrap();
    let host = new_host("end-input");
    *host.link.lock().unwrap() = Some(link);
    let local = scratch("end-input-local");
    let mut app = remote_workspace_app(&local, &scratch("end-input-cache"));
    let mut terminal = robotou_term::TerminalPane::new(local);
    terminal.set_host_dialer(Arc::new(move || Ok(client.clone())));
    terminal.run_command(
        "term.remote_mode",
        &["on".into()],
        &mut robotou_core::Ctx::new(),
    );
    app.panes.insert(app.docks.terminal, Box::new(terminal));
    app.execute("remote.terminal", Vec::new()).unwrap();
    wait_until(&mut app, "attachment", |app| {
        app.panes[&app.docks.terminal].host_terminal_shown("dev (remote)")
    });
    let input = "x".repeat(2 * 1024 * 1024);
    app.panes
        .get_mut(&app.docks.terminal)
        .unwrap()
        .run_in_named_session("dev (remote)", &input)
        .unwrap()
        .unwrap();
    window_full.recv_timeout(Duration::from_secs(3)).unwrap();
    app.execute(
        "sessions.end",
        vec![
            "host".into(),
            crate::remote::host_session_name("dev", "/home/deb/p", None),
        ],
    )
    .unwrap();
    assert!(
        kill_seen
            .recv_timeout(Duration::from_millis(1_200))
            .is_err(),
        "End killed while the accepted write was still making no progress"
    );
    resume.send(()).unwrap();
    let received = kill_seen.recv_timeout(Duration::from_secs(3)).unwrap();
    credit.join().unwrap();
    server.join().unwrap();
    assert_eq!(
        received,
        input.len() + 1,
        "End killed before the accepted write drained"
    );
}

#[cfg(unix)]
#[test]
fn quit_ends_a_host_session_whose_sub_tab_was_already_closed() {
    use crate::remote::host_session_name;
    use robotou_core::Pane;

    let (link, client, run, _server) = host_with_server("quit-hidden");
    let first = host_session_name("dev", "/home/deb/p", None);
    let second = host_session_name("dev", "/home/deb/p", Some("2"));
    for name in [&first, &second] {
        client
            .attach(name, &run.to_string_lossy(), "sh", 24, 80)
            .unwrap()
            .detach();
    }
    let local = scratch("quit-hidden-local");
    let mut app = remote_workspace_app(&local, &scratch("quit-hidden-cache"));
    let mut terminal = robotou_term::TerminalPane::new(local);
    terminal.set_host_dialer(Arc::new(move || {
        link.try_client().map(|(client, _)| client)
    }));
    terminal.run_command(
        "term.remote_mode",
        &["on".into()],
        &mut robotou_core::Ctx::new(),
    );
    app.panes.insert(app.docks.terminal, Box::new(terminal));
    app.execute("remote.terminal", Vec::new()).unwrap();
    app.execute("remote.terminal_new", vec!["2".into()])
        .unwrap();
    wait_until(&mut app, "both host terminals", |app| {
        app.panes[&app.docks.terminal].host_terminal_shown("dev (remote)")
            && app.panes[&app.docks.terminal].host_terminal_shown("dev (remote) 2")
    });
    app.run_on_terminal("term.close_named", &["dev (remote) 2".into()]);
    wait_until(&mut app, "second terminal hidden", |_| {
        client
            .list()
            .unwrap()
            .iter()
            .any(|session| session.name == second && session.clients == 0)
    });
    let started = Instant::now();
    confirm_quit(&mut app);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(1_500),
        "quit waited too long: {elapsed:?}"
    );
    wait_for_no_sessions(&client);
    let still_running = host_sessions_of(&client);
    client.stop().unwrap();
    assert!(
        !still_running.contains(&second),
        "the hidden host session survived quit: {still_running:?}"
    );
}

#[cfg(unix)]
#[test]
fn ending_a_connecting_host_session_cancels_its_sub_tab() {
    use crate::remote::host_session_name;
    use robotou_core::Pane;

    let (link, client, run, _server) = host_with_server("end-connecting");
    let name = host_session_name("dev", "/home/deb/p", None);
    client
        .attach(&name, &run.to_string_lossy(), "sh", 24, 80)
        .unwrap()
        .detach();
    let local = scratch("end-connecting-local");
    let mut app = remote_workspace_app(&local, &scratch("end-connecting-cache"));
    let ready = Arc::new(AtomicBool::new(false));
    let dial_ready = Arc::clone(&ready);
    let mut terminal = robotou_term::TerminalPane::new(local);
    terminal.set_host_dialer(Arc::new(move || {
        if dial_ready.load(Ordering::SeqCst) {
            link.try_client().map(|(client, _)| client)
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
        }
    }));
    terminal.run_command(
        "term.remote_mode",
        &["on".into()],
        &mut robotou_core::Ctx::new(),
    );
    app.panes.insert(app.docks.terminal, Box::new(terminal));
    app.execute("remote.terminal", Vec::new()).unwrap();
    assert!(app.terminal_has("dev (remote)"));
    assert!(!app.panes[&app.docks.terminal].host_terminal_shown("dev (remote)"));
    app.execute("sessions.open", Vec::new()).unwrap();
    app.execute("sessions.end", vec!["host".into(), name.clone()])
        .unwrap();
    assert!(!app.terminal_has("dev (remote)"));
    wait_until(&mut app, "host session ended", |_| {
        !host_sessions_of(&client).contains(&name)
    });
    ready.store(true, Ordering::SeqCst);
    app.run_on_terminal("term.connection_ready", &[]);
    let started = Instant::now();
    let mut recreated = false;
    while started.elapsed() < Duration::from_millis(200) {
        app.tick();
        if host_sessions_of(&client).contains(&name) {
            recreated = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    client.stop().unwrap();
    assert!(!recreated, "the ended host session was recreated");
}

#[cfg(unix)]
#[test]
fn create_host_session_in_picker_resumes_only_that_instance_and_does_not_save_a_tab() {
    let (_link, client, run, _server) = host_with_server("create-host-picker");
    let mut app =
        remote_workspace_app(&scratch("create-host-local"), &scratch("create-host-cache"));
    let root = run.canonicalize().unwrap().to_string_lossy().into_owned();
    app.remote.workspace.as_mut().unwrap().root = root.clone();
    let saved = app.remote.workspace.as_ref().unwrap().terminals.clone();
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    app.execute("sessions.open", vec![]).unwrap();
    app.execute("sessions.host", vec![]).unwrap();
    wait_until(
        &mut app,
        "missing create entry",
        |a| matches!(&a.mode,Mode::HostSessions(p) if p.rows().iter().any(|s|s.contains("New session on host"))),
    );
    app.handle_key(enter);
    app.handle_paste("test build");
    assert!(screen_text_sized(&mut app, 34, 10).contains("test build"));
    app.handle_key(KeyCode::Esc.into());
    assert!(matches!(&app.mode,Mode::HostSessions(p) if !p.creating()));
    assert!(client.list().unwrap().is_empty());
    app.handle_key(enter);
    app.handle_paste("test build");
    app.handle_key(enter);
    app.handle_key(enter);
    wait_until(&mut app, "host session not shown", |a| {
        a.panes[&a.docks.terminal].host_terminal_shown("test build (host)")
    });
    assert_eq!(app.remote.workspace.as_ref().unwrap().terminals, saved);
    let list = client.workspaces().unwrap();
    assert_eq!(list.workspaces.len(), 1);
    assert_eq!(list.workspaces[0].root, root);
    assert_eq!(list.workspaces[0].sessions.len(), 1);
    let live = &list.workspaces[0].sessions[0];
    assert_eq!(live.session.display_name, "test build");
    assert!(live.instance.is_some());
    let name = live.session.name.clone();
    assert!(app.modal.is_none());
    app.run_on_terminal("term.close_named", &["test build (host)".into()]);
    wait_until(&mut app, "host shell not detached", |_| {
        client
            .list()
            .unwrap()
            .iter()
            .any(|s| s.name == name && s.clients == 0)
    });
    assert_eq!(app.remote.workspace.as_ref().unwrap().terminals, saved);
    app.execute("sessions.open", vec![]).unwrap();
    wait_until(&mut app, "detached session missing", |a| {
        screen_text_sized(a, 160, 32).contains("test build")
    });
    assert_eq!(app.remote.workspace.as_ref().unwrap().terminals, saved);
    app.execute("sessions.show", vec!["host".into(), name.clone()])
        .unwrap();
    wait_until(&mut app, "host shell did not resume", |a| {
        a.panes[&a.docks.terminal].host_terminal_shown("test build (host)")
    });
    assert_eq!(
        client.workspaces().unwrap().workspaces[0].sessions[0].instance,
        live.instance
    );
    assert_eq!(app.remote.workspace.as_ref().unwrap().terminals, saved);
    client.kill(&name).unwrap();
}

#[cfg(unix)]
#[test]
fn create_host_session_validates_the_name_and_workspace_before_submitting() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let (_link, client, run, _server) = host_with_server("create-host-checks");
    let mut app = remote_workspace_app(
        &scratch("create-checks-local"),
        &scratch("create-checks-cache"),
    );
    app.remote.workspace.as_mut().unwrap().root =
        run.canonicalize().unwrap().to_string_lossy().into_owned();
    app.execute("sessions.host_new", vec![]).unwrap();
    app.handle_paste(&"x".repeat(65));
    app.handle_key(KeyCode::Enter.into());
    assert!(screen_text_sized(&mut app, 100, 25).contains("64 UTF-16"));
    app.workspace_generation += 1;
    app.handle_key(KeyCode::Enter.into());
    assert!(matches!(app.mode, Mode::Normal));
    assert!(client.list().unwrap().is_empty());
    app.execute("sessions.host_new", vec![]).unwrap();
    app.handle_paste("from mouse");
    let _ = screen_text_sized(&mut app, 100, 25);
    let area = crate::ui::popup_area(app.screen);
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: area.x + 2,
        row: area.y + 2,
        modifiers: KeyModifiers::NONE,
    });
    wait_until(&mut app, "mouse create did not attach", |a| {
        a.panes[&a.docks.terminal].host_terminal_shown("from mouse (host)")
    });
    assert_eq!(client.list().unwrap().len(), 1);
    app.run_on_terminal("term.close", &[]);
    wait_until(
        &mut app,
        "mouse-created shell should survive closing the tab",
        |_| client.list().unwrap()[0].clients == 0,
    );
    client.kill(&client.list().unwrap()[0].name).unwrap();
}

#[cfg(unix)]
#[test]
fn create_host_session_honours_remaps_and_keeps_equal_labels_separate() {
    let (_link, client, run, _server) = host_with_server("create-host-duplicate");
    let mut app = remote_workspace_app(
        &scratch("create-duplicate-local"),
        &scratch("create-duplicate-cache"),
    );
    app.remote.workspace.as_mut().unwrap().root =
        run.canonicalize().unwrap().to_string_lossy().into_owned();
    app.keymap
        .merge_toml("[[bind]]\nkey='ctrl+n'\ncommand='term.new'\n")
        .unwrap();
    for tab in ["构建 (host)", "构建 (host) 2"] {
        app.execute("sessions.host", vec![]).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert!(matches!(&app.mode,Mode::HostSessions(p) if p.creating()));
        app.handle_paste("构建");
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        wait_until(&mut app, "new host session", |a| {
            a.panes[&a.docks.terminal].host_terminal_shown(tab)
        });
    }
    let sessions = client.list().unwrap();
    assert_eq!(sessions.len(), 2);
    assert_ne!(sessions[0].name, sessions[1].name);
    for session in sessions {
        assert_eq!(session.display_name, "构建");
        client.kill(&session.name).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn add_from_host_discovers_unassigned_shells_only_for_the_current_workspace_generation() {
    let (_link, client, run, _server) = host_with_server("import-picker");
    let mut app = remote_workspace_app(&scratch("import-local"), &scratch("import-cache"));
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let listed = |a: &mut App| matches!(&a.mode, Mode::HostSessions(p) if p.rows().iter().any(|row|row.contains("foreign-shell")));
    app.execute("sessions.host", vec![]).unwrap();
    app.handle_key(press(KeyCode::Esc));
    assert!(matches!(app.mode, Mode::Normal));
    client
        .attach("foreign-shell", &run.to_string_lossy(), "sh", 24, 80)
        .unwrap()
        .detach();
    app.execute("sessions.host", vec![]).unwrap();
    wait_until(&mut app, "host picker", listed);
    app.workspace_generation += 1;
    app.handle_key(press(KeyCode::Enter));
    assert!(matches!(app.mode, Mode::Normal));
    assert!(!app.terminal_has("foreign-shell (host)"));
    app.execute("sessions.host", vec![]).unwrap();
    app.handle_paste("FOREIGN");
    wait_until(&mut app, "updated picker", listed);
    app.handle_key(press(KeyCode::F(5)));
    wait_until(&mut app, "refreshed picker", listed);
    let _ = screen_text_sized(&mut app, 32, 10);
    let saved = app.remote.workspace.as_ref().unwrap().terminals.clone();
    app.handle_key(press(KeyCode::Enter));
    wait_until(&mut app, "imported terminal", |a| {
        a.panes[&a.docks.terminal].host_terminal_shown("foreign-shell (host)")
    });
    assert_eq!(app.remote.workspace.as_ref().unwrap().terminals, saved);
    client.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn host_session_import_confirms_sharing_before_switching_only_to_the_owning_workspace() {
    let data = tempfile::tempdir().unwrap();
    let _guard = crate::workspaces::test_data_dir(data.path());
    let (_link, client, run, _server) = host_with_server("import-workspace");
    let root = run.canonicalize().unwrap().to_string_lossy().into_owned();
    let _peer = client
        .attach_with_options(
            "other-terminal",
            &root,
            "/bin/sh",
            24,
            80,
            robotou_server::AttachOptions {
                workspace_root: Some(root.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let mut app =
        remote_workspace_app(&scratch("import-current"), &scratch("import-current-cache"));
    let mut other = remote_workspace_app(&scratch("import-owner"), &scratch("import-owner-cache"));
    app.desk.id = 10;
    app.session_name = "first".into();
    other.desk.id = 20;
    other.session_name = "owner".into();
    other.remote.workspace.as_mut().unwrap().root = root;
    let mut desk = crate::desk::Desk::default();
    desk.park_for_test(other);
    desk.sync(&mut app);
    app.execute("sessions.open", vec![]).unwrap();
    let choose = |app: &mut App| {
        app.execute("sessions.host", vec![]).unwrap();
        wait_until(
            app,
            "live inventory",
            |a| matches!(&a.mode,Mode::HostSessions(p) if p.rows().iter().any(|s|s.contains("other-terminal"))),
        );
        app.handle_key(KeyCode::Enter.into());
        assert!(matches!(app.mode, Mode::Confirm(_)));
    };
    choose(&mut app);
    app.handle_key(KeyCode::Esc.into());
    desk.poll(&mut app);
    assert_eq!(app.desk.id, 10);
    assert_eq!(app.modal, Some(crate::app::Launcher::Sessions));
    choose(&mut app);
    app.answer_confirm(true);
    assert!(desk.poll(&mut app));
    assert_eq!(app.desk.id, 20);
    assert_eq!(app.modal, None);
    wait_until(&mut app, "attached in the owning workspace", |a| {
        a.panes[&a.docks.terminal].host_terminal_shown("other-terminal (host)")
    });
    client.stop().unwrap();
}

#[cfg(unix)]
#[test]
fn sessions_shared_name_keeps_the_attach_key_and_follows_another_client() {
    use ratatui::crossterm::event::{KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
    let (_link, client, run, _server) = host_with_server("sessions-shared-name");
    let key = crate::remote::host_session_name("dev", "/home/deb/p", None);
    let cwd = run.to_string_lossy();
    client.attach(&key, &cwd, "sh", 24, 80).unwrap().detach();
    let mut app = remote_workspace_app(&scratch("shared-local"), &scratch("shared-cache"));
    app.execute("sessions.open", vec![]).unwrap();
    let screen = |app: &mut App| screen_text_sized(app, 180, 32);
    wait_until(&mut app, "missing terminal", |a| screen(a).contains(&key));
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let ctrl = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
    let f2 = press(KeyCode::F(2));
    let enter = press(KeyCode::Enter);
    let esc = press(KeyCode::Esc);
    app.handle_key(f2);
    assert!(matches!(app.mode, Mode::SessionLabel(_)));
    app.handle_paste("draft");
    app.handle_paste("bad\nline");
    app.handle_key(enter);
    assert!(screen_text_sized(&mut app, 32, 11).contains("draft"));
    assert!(screen(&mut app).contains("64 UTF-16"));
    app.handle_key(esc);
    assert!(client.list().unwrap()[0].display_name.is_empty());

    app.open_context_menu((1, 1));
    let Mode::Context(menu) = &mut app.mode else {
        panic!()
    };
    menu.selected = menu
        .items
        .iter()
        .position(|item| item.label == "Rename shared terminal…")
        .unwrap();
    app.handle_key(enter);
    assert!(matches!(app.mode, Mode::SessionLabel(_)));
    app.handle_paste("build 1");
    app.handle_key(press(KeyCode::Left));
    app.handle_paste("编译");
    app.handle_key(ctrl('s'));
    app.handle_key(KeyEvent::new_with_kind(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    app.handle_key(esc);
    assert!(matches!(app.mode, Mode::SessionLabel(_)));
    wait_until(&mut app, "rename not published", |a| {
        // The test buffer has a blank continuation cell after each wide glyph.
        matches!(a.mode, Mode::Normal) && screen(a).replace(' ', "").contains("build编译1")
    });
    assert_eq!(client.list().unwrap()[0].name, key);
    assert_eq!(client.list().unwrap()[0].display_name, "build 编译1");
    let again = client.attach(&key, &cwd, "sh", 24, 80).unwrap();
    assert_eq!(client.list().unwrap().len(), 1);
    again.detach();

    app.handle_key(f2);
    app.handle_key(ctrl('u'));
    app.handle_paste("local draft");
    client.set_session_label(&key, "changed elsewhere").unwrap();
    app.handle_key(enter);
    wait_until(&mut app, "stale rename not rejected", |a| {
        screen(a).contains("Reopen the editor")
    });
    assert!(screen(&mut app).contains("local draft"));
    app.handle_key(esc);
    wait_until(&mut app, "stale list", |a| {
        screen(a).contains("changed elsewhere")
    });

    // Observe a remote change without F5, before the three-second fallback.
    let since = Instant::now();
    client.set_session_label(&key, "watch update").unwrap();
    wait_until(&mut app, "watch did not refresh", |a| {
        screen(a).contains("watch update")
    });
    assert!(since.elapsed() < Duration::from_secs(3));
    app.handle_key(f2);
    let click = |a: &mut App, label: &str| {
        let screen = screen_text_sized(a, 34, 12);
        let (row, column) = screen
            .lines()
            .enumerate()
            .filter_map(|(y, line)| line.find(label).map(|x| (y, x)))
            .last()
            .unwrap_or_else(|| panic!("missing {label}:\n{screen}"));
        let column = screen.lines().nth(row).unwrap()[..column].chars().count();
        a.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: column as u16,
            row: row as u16,
            modifiers: KeyModifiers::NONE,
        });
    };
    click(&mut app, "Clear name");
    click(&mut app, "Save");
    wait_until(&mut app, "reset did not finish", |a| {
        matches!(a.mode, Mode::Normal)
    });
    assert!(client.list().unwrap()[0].display_name.is_empty());
    client.kill(&key).unwrap();
}

#[cfg(unix)]
#[test]
fn the_sessions_tab_lists_the_workspaces_host_terminals_and_ends_one_after_asking() {
    use crate::remote::host_session_name;
    let (link, client, run, _server) = host_with_server("sessions-tab");
    let cwd = run.to_string_lossy().into_owned();
    let first = host_session_name("dev", "/home/deb/p", None);
    let second = host_session_name("dev", "/home/deb/p", Some("2"));
    let other_folder = host_session_name("dev", "/home/deb/q", None);
    for name in [
        &first,
        &second,
        &other_folder,
        "robotou-dev",
        "someone-elses",
    ] {
        client.attach(name, &cwd, "sh", 24, 80).unwrap().detach();
    }
    let local = scratch("local-sessions-tab");
    let mut app = remote_workspace_app(&local, &scratch("cache-sessions-tab"));
    // This test needs live attachments; the app's ordinary test terminal is detached.
    let mut terminal = robotou_term::TerminalPane::new(local);
    terminal.set_host_dialer(Arc::new(move || {
        link.try_client().map(|(client, _)| client)
    }));
    let mut ctx = robotou_core::Ctx::new();
    assert!(robotou_core::Pane::run_command(
        &mut terminal,
        "term.remote_mode",
        &["on".into()],
        &mut ctx,
    ));
    app.panes.insert(app.docks.terminal, Box::new(terminal));
    app.execute("remote.terminal", Vec::new()).unwrap();
    app.execute("remote.terminal_new", vec!["2".into()])
        .unwrap();
    app.execute("sessions.open", Vec::new()).unwrap();
    let row_of = |screen: &str, name: &str| {
        screen
            .lines()
            .find(|l| l.contains(&format!(" {name} ")))
            .map(str::to_string)
    };
    wait_until(
        &mut app,
        "the host's sessions were never listed as shown",
        |app| {
            let screen = screen_text_sized(app, 220, 50);
            row_of(&screen, &second).is_some_and(|r| r.contains("● here "))
                && row_of(&screen, &first).is_some_and(|r| r.contains("● here "))
        },
    );
    let screen = screen_text_sized(&mut app, 400, 50);
    assert!(
        row_of(&screen, "robotou-dev").is_some_and(|r| r.contains("old name")),
        "{screen}"
    );
    assert!(
        !screen.contains(&other_folder) && !screen.contains("someone-elses"),
        "another folder's and others' sessions are left out:\n{screen}"
    );

    // Ending the second: its sub-tab closes (so nothing starts it again) and the host ends it.
    app.execute("sessions.end", vec!["host".into(), second.clone()])
        .unwrap();
    assert!(!app.terminal_has("dev (remote) 2"));
    assert_eq!(
        app.remote.workspace.as_ref().unwrap().terminals,
        ["dev (remote)"]
    );
    wait_until(&mut app, "the host never ended it", |_| {
        !host_sessions_of(&client).contains(&second)
    });
}

#[test]
fn host_sessions_are_told_apart_by_workspace_and_old_names() {
    use crate::remote::{host_session_extra, host_session_name, old_host_session_name};
    let first = host_session_name("dev", "/home/deb/p", None);
    let named = host_session_name("dev", "/home/deb/p", Some("build"));
    assert_eq!(host_session_extra("dev", "/home/deb/p", &first), Some(""));
    assert_eq!(
        host_session_extra("dev", "/home/deb/p", &named),
        Some("build")
    );
    assert_eq!(host_session_extra("dev", "/home/deb/q", &first), None);
    assert_eq!(
        host_session_extra("dev", "/home/deb/p", &format!("{first}x")),
        None
    );

    assert!(old_host_session_name("dev", "robotou-dev"));
    assert!(old_host_session_name("dev", "robotou-dev-2"));
    assert!(old_host_session_name(
        "100.96.0.2",
        "robotou-100_96_0_2-build"
    ));
    assert!(!old_host_session_name("dev", &first), "a folder's own");
    assert!(!old_host_session_name("dev", &named));
    assert!(
        !old_host_session_name("dev", "robotou-devbox"),
        "another host"
    );
    assert!(!old_host_session_name("dev", "work"));
}

/// A host with neither tmux nor a robotou server, and one with the server robotou installs.
fn probe_report(extra: &str) -> Result<RunOutput, SshError> {
    Ok(RunOutput {
        status: Some(0),
        stdout: format!(
            "robotou-probe-begin\nos=Linux\narch=x86_64\nhome=/home/deb\nshell=/bin/bash\n{extra}robotou-probe-end\n"
        )
        .into_bytes(),
        stderr: String::new(),
    })
}

fn message(app: &App) -> String {
    app.status
        .as_ref()
        .map(|(m, _)| m.clone())
        .unwrap_or_default()
}

fn wait_for_message(app: &mut App, needle: &str) {
    let start = Instant::now();
    while !message(app).contains(needle) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no {needle:?}; last: {:?}",
            message(app)
        );
        app.tick();
        std::thread::sleep(Duration::from_millis(1));
    }
}

static INSTALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[test]
fn remote_lsp_install_prompts_and_status_name_the_workspace_host() {
    let (_host, mut app) = test_workspace("lsp-scope");
    app.route_lsp(robotou_core::LspReply::InstallQuestion {
        language: "python".into(),
        server: "pyright-langserver".into(),
    });
    let crate::modes::Mode::Context(menu) = &app.mode else {
        panic!("no install question")
    };
    let question = menu.question.as_deref().unwrap();
    assert!(
        question.contains("deb@dev") && question.contains("all your projects"),
        "{question}"
    );
    assert!(app.lsp_status_text().starts_with("deb@dev ·"));
}

#[test]
fn a_server_install_only_provisions_reviewed_language_tools_after_the_server() {
    let (mut app, _) = app_with(probe_report(""));
    app.lsp = robotou_lsp::LspManager::new(robotou_lsp::LspConfig::defaults(), ".".into());
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    for args in [
        vec!["--lsp"],
        vec!["--lsp", "rust,unknown"],
        vec!["--lsp", "python,"],
        vec!["--lsp", "rust", "--from", "archive"],
        vec!["--lsp", "python", "deb@dev", "--confirmed"],
    ] {
        app.remote_server_install(&args.into_iter().map(String::from).collect::<Vec<_>>());
        assert!(!matches!(app.mode, crate::modes::Mode::Confirm(_)));
        assert!(app.job_views().is_empty());
    }
    let args = ["--lsp".into(), "rust,python,rust".into()];
    app.open_palette(">remote server install --lsp rust,python,rust");
    press(&mut app, KeyCode::Enter);
    let asked = crate::confirm::asked(&app);
    assert!(
        asked.contains("deb@dev")
            && asked.contains("rust,python")
            && !asked.contains("rust,python,rust"),
        "{asked}"
    );
    app.answer_confirm(false);
    assert!(app.job_views().is_empty());
    app.remote.deploy.install = |job, _, _, _| {
        assert_eq!(job.destination, "deb@dev");
        assert_eq!(job.tools.len(), 2);
        Err("server upload failed".into())
    };
    app.remote_server_install(&args);
    app.answer_confirm(true);
    wait_for_message(&mut app, "server upload failed");
    settle(&mut app);
    app.remote.deploy.install = |_, _, _, _| Ok("/home/deb/.robotou/bin/robotou".into());
    app.remote.deploy.provision_lsp = |job, _, _| {
        assert_eq!(job.destination, "deb@dev");
        assert_eq!(job.tools[0].language, "rust");
        assert_eq!(job.tools[1].language, "python");
        "python: missing npm".into()
    };
    app.remote_server_install(&args);
    app.answer_confirm(true);
    wait_for_message(&mut app, "python: missing npm");
    assert!(message(&app).contains("installed the robotou server"));
}

/// `remote server install --from <archive>` says so in the box and hands the archive to the
/// install, which then needs no internet.
#[test]
fn a_server_install_from_a_copied_archive_takes_that_archive() {
    let (mut app, _fake) = app_with(probe_report(""));
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("robotou-x86_64-unknown-linux-musl.tar.gz");
    std::fs::write(&archive, b"x").unwrap();
    app.remote.deploy.install = |job, _, _, _| {
        let archive = job.archive.as_ref().expect("the archive is passed on");
        assert!(archive.ends_with("robotou-x86_64-unknown-linux-musl.tar.gz"));
        Ok("/home/deb/.robotou/bin/robotou (robotou-x86_64-unknown-linux-musl.tar.gz)".into())
    };
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    // A file that is not there is said at once.
    app.execute(
        "remote.server_install",
        vec![
            "--from".into(),
            dir.path()
                .join("nope.tar.gz")
                .to_string_lossy()
                .into_owned(),
        ],
    )
    .unwrap();
    assert!(message(&app).contains("no such file"), "{}", message(&app));
    let from = archive.to_string_lossy().into_owned();
    app.execute("remote.server_install", vec!["--from".into(), from.clone()])
        .unwrap();
    let asked = crate::confirm::asked(&app);
    assert!(asked.contains(&format!("from {from}")), "{asked}");
    press(&mut app, KeyCode::Char('y'));
    wait_for_message(&mut app, "installed the robotou server");
}

/// A server install shows as a job with its phase and amount, and stopping it in the jobs list
/// reaches the install, which gives up.
#[test]
fn a_server_install_shows_its_progress_and_stops_from_the_jobs_list() {
    let (mut app, _fake) = app_with(probe_report(""));
    app.remote.deploy.install = |_, _, _, progress| {
        progress.phase("uploading");
        progress.progress(3 << 20, Some(10 << 20), robotou_core::jobs::Unit::Bytes);
        let until = Instant::now() + Duration::from_secs(20);
        while !progress.cancelled() {
            assert!(Instant::now() < until, "never stopped");
            std::thread::sleep(Duration::from_millis(5));
        }
        Err("stopped".into())
    };
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    app.execute("remote.server_install", vec!["deb@dev".into()])
        .unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    let line = loop {
        let views = app.job_views();
        // phase() clears the previous total. Wait for the separate progress() update
        // before asserting the byte counts and percentage in the rendered line.
        if let Some(view) = views
            .iter()
            .find(|v| v.phase.is_some() && v.total.is_some())
        {
            break view.line();
        }
        assert!(Instant::now() < until, "no job: {views:?}");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(
        line.starts_with(
            "installing the robotou server on deb@dev · uploading · 3.0 MB of 10.0 MB · 30%"
        ),
        "{line}"
    );
    let shown = crate::tests::screen(&mut app);
    assert!(shown.contains("installing the robotou server"), "{shown}");

    app.execute("jobs.list", Vec::new()).unwrap();
    let listed = crate::tests::screen(&mut app);
    assert!(
        listed.contains("Jobs") && listed.contains("30%"),
        "{listed}"
    );
    app.handle_key(ratatui::crossterm::event::KeyEvent::new(
        ratatui::crossterm::event::KeyCode::Char('x'),
        ratatui::crossterm::event::KeyModifiers::NONE,
    ));
    wait_for_message(&mut app, "stopped");
    let until = Instant::now() + Duration::from_secs(20);
    while !app.job_views().is_empty() {
        assert!(Instant::now() < until, "the job stayed");
        app.tick();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!crate::tests::screen(&mut app).contains("installing the robotou server"));
}

#[test]
fn a_host_without_a_server_is_offered_it_which_installs_once_agreed() {
    let (mut app, fake) = app_with(probe_report(""));
    app.remote.deploy.install = |job, _, _, _| {
        assert_eq!(job.destination, "deb@dev");
        assert_eq!(job.home, "/home/deb");
        assert_eq!(job.target, "x86_64-unknown-linux-musl");
        INSTALLS.fetch_add(1, Ordering::SeqCst);
        Ok("/home/deb/.robotou/bin/robotou (abc1234)".into())
    };
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    assert!(
        message(&app).contains("remote server install puts it there"),
        "{}",
        message(&app)
    );
    // Once per host.
    app.status = None;
    app.tick();
    assert_eq!(message(&app), "");

    app.execute("remote.server_install", Vec::new()).unwrap();
    let first = crate::confirm::asked(&app);
    assert!(
        first.contains("Install the robotou server on deb@dev?")
            && first.contains("/home/deb/.robotou/bin/robotou")
            && first.contains("SHA-256"),
        "{first}"
    );
    assert_eq!(
        INSTALLS.load(Ordering::SeqCst),
        0,
        "nothing before the user agrees"
    );

    let probes = fake.destinations.lock().unwrap().len();
    app.answer_confirm(true);
    assert!(message(&app).contains("installing"), "{}", message(&app));
    wait_for_message(&mut app, "installed the robotou server");
    assert_eq!(INSTALLS.load(Ordering::SeqCst), 1);
    settle(&mut app);
    assert!(
        fake.destinations.lock().unwrap().len() > probes,
        "the host is probed again"
    );
}

/// A host that has robotou's server once [`SERVER_PUT`] is set.
struct GetsServer;

static SERVER_PUT: AtomicBool = AtomicBool::new(false);

impl Transport for GetsServer {
    fn run(&self, _: &str, _: &str, _: Duration, _: &AtomicBool) -> Result<RunOutput, SshError> {
        if SERVER_PUT.load(Ordering::SeqCst) {
            probe_ok()
        } else {
            probe_report("")
        }
    }
}

#[test]
fn opening_a_folder_on_a_host_without_a_server_offers_it_and_opens_the_folder_after() {
    new_host("offer");
    let (mut app, _) = app_with(probe_ok());
    app.remote.transport = Arc::new(GetsServer);
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch("cache-offer"));
    app.remote.deploy.install = |job, _, _, _| {
        assert_eq!(job.destination, "deb@dev");
        SERVER_PUT.store(true, Ordering::SeqCst);
        Ok("/home/deb/.robotou/bin/robotou (abc1234)".into())
    };
    let asked = |app: &App| match &app.mode {
        Mode::Context(menu) => menu.question.clone().unwrap_or_default(),
        _ => String::new(),
    };
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    assert_eq!(asked(&app), "deb@dev needs robotou's server");
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
    let shown = format!("{:?}", terminal.backend().buffer());
    for text in [
        "needs robotou's server",
        "/home/deb/.robotou/bin/robotou",
        "Not now",
    ] {
        assert!(shown.contains(text), "{text}: {shown}");
    }
    assert!(!shown.contains("all actions"));

    // Both answers remain reachable: move to Install, then back to the empty-command answer.
    press(&mut app, KeyCode::Up);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    for _ in 0..5 {
        app.tick();
    }
    assert!(matches!(app.mode, Mode::Normal) && app.remote.workspace.is_none());
    assert!(!SERVER_PUT.load(Ordering::SeqCst));

    // Asked for again, and agreed to: no second question, and the folder opens.
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(&mut app);
    assert!(!asked(&app).is_empty());
    press(&mut app, KeyCode::Up);
    press(&mut app, KeyCode::Enter);
    wait_until(&mut app, "the folder did not open", |app| {
        app.remote.workspace.is_some()
    });
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn install_upgrades_a_server_refuses_hosts_without_a_build_and_needs_a_connection() {
    let (mut app, _) = app_with(probe_report(""));
    app.execute("remote.server_install", Vec::new()).unwrap();
    assert!(message(&app).contains("ssh connect"), "{}", message(&app));

    let (mut app, _) = app_with(probe_report("server=/usr/local/bin/robotou\n"));
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    app.execute("remote.server_install", Vec::new()).unwrap();
    let asked = crate::confirm::asked(&app);
    assert!(
        asked.contains("Upgrade the robotou server on deb@dev?")
            && asked.contains("Existing sessions keep running"),
        "{asked}"
    );
    app.answer_confirm(false);
    // Not one robotou put there: remove leaves it alone.
    app.execute("remote.server_remove", Vec::new()).unwrap();
    assert!(
        message(&app).contains("robotou did not install"),
        "{}",
        message(&app)
    );

    let (mut app, _) = app_with(Ok(RunOutput {
        status: Some(0),
        stdout: b"robotou-probe-begin\nos=Linux\narch=riscv64\nhome=/home/deb\nrobotou-probe-end\n"
            .to_vec(),
        stderr: String::new(),
    }));
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    assert!(
        message(&app).contains("build robotou there")
            && !message(&app).contains("remote server install"),
        "no offer without a build: {}",
        message(&app)
    );
    app.execute("remote.server_install", Vec::new()).unwrap();
    assert!(
        message(&app).contains("no robotou build is published for Linux riscv64"),
        "{}",
        message(&app)
    );
}

#[test]
fn remove_asks_first_then_runs_the_hosts_uninstall() {
    let (mut app, fake) = app_with(probe_report("server=/home/deb/.robotou/bin/robotou\n"));
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    app.execute("remote.server_remove", Vec::new()).unwrap();
    let asked = crate::confirm::asked(&app);
    assert!(asked.contains("ending the terminals it keeps"), "{asked}");
    // Cancel leaves the server alone; the next ask asks again.
    let before = fake.destinations.lock().unwrap().len();
    app.answer_confirm(false);
    assert_eq!(fake.destinations.lock().unwrap().len(), before);
    app.execute("remote.server_remove", Vec::new()).unwrap();
    assert!(crate::confirm::asked(&app).contains("Remove"));
    app.answer_confirm(true);
    wait_for_message(&mut app, "removed the robotou server from deb@dev");
    assert!(fake.destinations.lock().unwrap().len() > before);
}

/// The Sessions tab lists the workspace's kept jobs through the host's server (others' with
/// `o`), shows a job's output in an editor tab, runs one again, ends one, forgets the finished
/// ones, and tells a job's end on the status line while the tab is not in front.
#[cfg(unix)]
#[test]
fn the_sessions_tab_lists_shows_ends_and_forgets_the_hosts_jobs() {
    use robotou_remote::server_files::Link;
    use robotou_server::jobs::JobState;
    let host = new_host("jobs-tab");
    let server = InProcessServer::start("jobs-tab");
    let run = server.path();
    let place = server.place.clone();
    let dial = place.clone();
    let link = Arc::new(robotou_remote::HostLink::new(move || {
        robotou_server::Client::connect(&dial).map(Link::client)
    }));
    *host.link.lock().unwrap() = Some(link.clone());
    let (client, _) = link.client().unwrap();
    let cwd = run.to_string_lossy().into_owned();
    let start = |line: &str, name: &str, workspace: &str| {
        let argv = ["sh", "-c", line].map(String::from);
        client
            .job_start(&argv, &cwd, &Default::default(), name, workspace)
            .unwrap()
    };
    let mine = "/home/deb/p";
    let failed = start("echo job-output-$((6*7)); exit 3", "check-build", mine);
    start("true", "elsewhere-job", "/home/deb/q");
    let ssh = Arc::new(FakeSsh {
        answer: probe_ok(),
        destinations: Mutex::new(Vec::new()),
    });
    let mut app =
        remote_workspace_app_with(&scratch("local-jobs-tab"), &scratch("cache-jobs-tab"), ssh);
    app.execute("sessions.open", Vec::new()).unwrap();
    wait_until(&mut app, "the job was never listed as failed", |app| {
        let screen = screen_text_sized(app, 220, 50);
        screen.contains("failed 3") && screen.contains("check-build")
    });
    let screen = screen_text_sized(&mut app, 220, 50);
    assert!(screen.contains("Jobs on the host"), "{screen}");
    assert!(!screen.contains("elsewhere-job"), "{screen}");
    app.execute("sessions.others", Vec::new()).unwrap();
    wait_until(
        &mut app,
        "other workspaces' jobs were never listed",
        |app| {
            let screen = screen_text_sized(app, 220, 50);
            screen.contains("elsewhere-job") && screen.contains("another workspace")
        },
    );

    // A job of the workspace that ends while the tab is not in front is told.
    let slow = start("sleep 4", "slow-one", mine);
    wait_until(&mut app, "the running job was never listed", |app| {
        app.sessions.running.contains(&slow)
    });
    app.focus = crate::app::Focus::Dock(crate::app::DockKind::Terminal);
    wait_until(&mut app, "its end was never told", |app| {
        status_line(app).contains("job ended: slow-one (exited 0)")
    });

    // Run again: the same command once more, in the workspace.
    app.execute("sessions.job_again", vec![failed.clone()])
        .unwrap();
    let mine_now = || client.jobs(Some(mine)).unwrap();
    let since = Instant::now();
    while mine_now().len() < 3 {
        assert!(
            since.elapsed() < Duration::from_secs(10),
            "{:?}",
            mine_now()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        mine_now()
            .iter()
            .filter(|j| j.name == "check-build")
            .count(),
        2
    );

    // Its output opens in an editor tab, with how it stands first.
    app.execute("sessions.job_show", vec![failed.clone()])
        .unwrap();
    wait_until(&mut app, "the output was never shown", |app| {
        screen_text_sized(app, 220, 50).contains("job-output-42")
    });
    let shown = std::fs::read_to_string(
        app.remote
            .cache_base
            .clone()
            .unwrap()
            .join(format!("jobs/{failed}.log")),
    )
    .unwrap();
    assert!(shown.starts_with("# check-build · failed 3 · "), "{shown}");

    // Ending one stops it; the finished ones are then forgotten together.
    let long = start("sleep 60", "long-one", mine);
    app.execute("sessions.job_end", vec![long.clone()]).unwrap();
    let ended = || {
        mine_now()
            .iter()
            .all(|j| matches!(j.state, JobState::Ended | JobState::Lost))
    };
    let since = Instant::now();
    while !ended() {
        assert!(
            since.elapsed() < Duration::from_secs(10),
            "{:?}",
            mine_now()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    app.execute("sessions.refresh", Vec::new()).unwrap();
    wait_until(&mut app, "the ended job was never listed", |app| {
        app.sessions
            .jobs
            .iter()
            .any(|j| j.id == long && j.state == JobState::Ended)
    });
    app.execute("sessions.job_forget", vec!["--finished".into()])
        .unwrap();
    let since = Instant::now();
    while !mine_now().is_empty() {
        assert!(
            since.elapsed() < Duration::from_secs(10),
            "{:?}",
            mine_now()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        client.jobs(None).unwrap().len(),
        1,
        "another workspace's job stays"
    );
}

/// Owns an in-process server, all its sessions, its serving thread, and its runtime directory.
#[cfg(unix)]
struct InProcessServer {
    owner: Option<tempfile::TempDir>,
    place: robotou_server::Place,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl InProcessServer {
    fn start(name: &str) -> Self {
        Self::start_with(name, Duration::ZERO, Duration::from_secs(10))
    }

    fn start_with(name: &str, ready_delay: Duration, ready_timeout: Duration) -> Self {
        let owner = tempfile::Builder::new()
            .prefix(&format!("robotou-{name}-server-"))
            .tempdir()
            .unwrap();
        let place = robotou_server::Place::at(owner.path().join("run"));
        let (ready, started) = std::sync::mpsc::channel();
        let at = place.clone();
        let thread = std::thread::Builder::new()
            .name(format!("robotou-{name}-server"))
            .spawn(move || {
                let _ = robotou_server::daemon::serve(&at, Duration::from_secs(600), move || {
                    std::thread::sleep(ready_delay);
                    let _ = ready.send(());
                });
            })
            .unwrap();
        // Establish ownership before the first fallible readiness operation. A timeout unwinds
        // through this guard's bounded shutdown and keep-on-doubt path.
        let server = Self {
            owner: Some(owner),
            place,
            thread: Some(thread),
        };
        started.recv_timeout(ready_timeout).unwrap();
        server
    }

    fn path(&self) -> PathBuf {
        self.owner.as_ref().unwrap().path().to_path_buf()
    }
}

#[cfg(unix)]
fn owned_job_ids(place: &robotou_server::Place) -> Option<Vec<String>> {
    let entries = match std::fs::read_dir(place.jobs_dir()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry.ok()?;
        if !entry.file_type().ok()?.is_dir() {
            continue;
        }
        ids.push(entry.file_name().into_string().ok()?);
    }
    Some(ids)
}

#[cfg(unix)]
fn owned_jobs_gone(place: &robotou_server::Place, ids: &[String]) -> Option<bool> {
    let mut gone = true;
    for id in ids {
        match std::fs::read(place.jobs_dir().join(id).join("job.json")) {
            Ok(bytes) => {
                let job: robotou_server::jobs::JobInfo = serde_json::from_slice(&bytes).ok()?;
                if matches!(
                    job.state,
                    robotou_server::jobs::JobState::Starting
                        | robotou_server::jobs::JobState::Running
                ) || job.keeper.is_some()
                {
                    gone = false;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(gone)
}

#[cfg(unix)]
fn server_lock_absent(place: &robotou_server::Place) -> bool {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(place.lock_path())
    {
        Ok(file) => {
            if file.try_lock().is_ok() {
                let _ = file.unlock();
                true
            } else {
                false
            }
        }
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(unix)]
impl Drop for InProcessServer {
    fn drop(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ids = None;
        while Instant::now() < deadline && ids.is_none() {
            ids = owned_job_ids(&self.place);
            if ids.is_none() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let mut jobs_stopped = false;
        if let Some(ids) = &ids {
            while Instant::now() < deadline {
                for id in ids {
                    let _ = std::fs::write(self.place.jobs_dir().join(id).join("stop"), "kill");
                }
                if owned_jobs_gone(&self.place, ids) == Some(true) {
                    jobs_stopped = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        // Client::connect includes its handshake timeout, so connection and stop both live in a
        // fallibly spawned task. This Drop only waits to its one deadline.
        let (done, stopped) = std::sync::mpsc::channel();
        let place = self.place.clone();
        let cleanup_spawned = std::thread::Builder::new()
            .name("robotou-test-server-cleanup".into())
            .spawn(move || {
                let stopped_ok = robotou_server::Client::connect(&place)
                    .and_then(|client| client.stop())
                    .is_ok();
                let _ = done.send(stopped_ok);
            })
            .is_ok();
        let cleanup_reported_stop = cleanup_spawned
            && stopped
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(false);
        while Instant::now() < deadline
            && self
                .thread
                .as_ref()
                .is_some_and(|thread| !thread.is_finished())
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        let thread_finished = self
            .thread
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished);
        let server_stopped =
            cleanup_reported_stop || (thread_finished && server_lock_absent(&self.place));
        if jobs_stopped && server_stopped && thread_finished {
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        } else if let Some(owner) = self.owner.take() {
            // A live or uncertain owner vetoes removal of socket, job and temporary files.
            let _ = owner.keep();
        }
    }
}

#[cfg(unix)]
#[test]
fn delayed_readiness_panics_through_the_server_guard() {
    let tag = format!("delayed-ready-{}", std::process::id());
    let prefix = format!("robotou-{tag}-server-");
    let result = std::panic::catch_unwind(|| {
        let _ = InProcessServer::start_with(
            &tag,
            Duration::from_millis(200),
            Duration::from_millis(20),
        );
    });
    assert!(result.is_err(), "delayed readiness unexpectedly succeeded");
    let leftovers: Vec<_> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .collect();
    assert!(
        leftovers.is_empty(),
        "readiness panic retained {leftovers:?}"
    );
}

#[cfg(unix)]
#[test]
fn unreadable_in_process_job_metadata_is_uncertain() {
    let owner = tempfile::tempdir().unwrap();
    let place = robotou_server::Place::at(owner.path().join("run"));
    std::fs::create_dir_all(place.jobs_dir().join("owned/job.json")).unwrap();
    let ids = owned_job_ids(&place).unwrap();
    assert_eq!(ids, ["owned"]);
    assert_eq!(owned_jobs_gone(&place, &ids), None);
}

/// A host with an in-process robotou server behind its files: the server's link, a client,
/// its scratch path, and the guard that shuts it down.
#[cfg(unix)]
fn host_with_server(
    name: &str,
) -> (
    Arc<robotou_remote::HostLink>,
    robotou_server::Client,
    PathBuf,
    InProcessServer,
) {
    use robotou_remote::server_files::Link;
    let host = new_host(name);
    let server = InProcessServer::start(name);
    let run = server.path();
    let place = server.place.clone();
    let dial = place.clone();
    let link = Arc::new(robotou_remote::HostLink::new(move || {
        robotou_server::Client::connect(&dial).map(Link::client)
    }));
    link.client().unwrap();
    *host.link.lock().unwrap() = Some(link.clone());
    let client = robotou_server::Client::connect(&place).unwrap();
    (link, client, run, server)
}

#[cfg(unix)]
#[test]
fn a_marked_job_that_ends_on_the_host_loses_its_mark() {
    use robotou_server::jobs::JobState;
    let (_link, client, run, _server) = host_with_server("sessions-marked-end");
    let cwd = run.to_string_lossy().into_owned();
    let job = client
        .job_start(
            &["sh".into(), "-c".into(), "sleep 60".into()],
            &cwd,
            &Default::default(),
            "marked-job",
            "/home/deb/p",
        )
        .unwrap();
    let ssh = Arc::new(FakeSsh {
        answer: probe_ok(),
        destinations: Mutex::new(Vec::new()),
    });
    let mut app = remote_workspace_app_with(
        &scratch("local-sessions-marked-end"),
        &scratch("cache-sessions-marked-end"),
        ssh,
    );
    app.execute("sessions.open", Vec::new()).unwrap();
    wait_until(&mut app, "the job was never listed", |app| {
        screen_text_sized(app, 220, 50).contains("marked-job")
    });

    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char('x'));
    press(&mut app, KeyCode::Char('y'));
    wait_until(&mut app, "the marked end never completed", |app| {
        status_line(app).contains("1 done, 0 not done")
    });
    wait_until(&mut app, "the ended job row was never shown", |app| {
        let ended = app
            .sessions
            .jobs
            .iter()
            .any(|item| item.id == job && item.state == JobState::Ended);
        let screen = screen_text_sized(app, 220, 50);
        ended && screen.contains("marked-job") && !screen.contains("Sessions (1 marked)")
    });
}

/// The rest of the Sessions tab (M8-5d) against a real server: a busy job's processor and
/// memory, renaming it, the tab's mark for an end it did not show, and a host terminal
/// interrupted and taken from another viewer.
#[cfg(unix)]
#[test]
fn the_sessions_tab_shows_use_renames_marks_interrupts_and_detaches() {
    let (_link, client, run, _server) = host_with_server("sessions-5d");
    let cwd = run.to_string_lossy().into_owned();
    let mine = "/home/deb/p";
    let start = |line: &str, name: &str| {
        let argv = ["sh", "-c", line].map(String::from);
        client
            .job_start(&argv, &cwd, &Default::default(), name, mine)
            .unwrap()
    };
    let spin = start("while :; do :; done", "spinner");
    let ssh = Arc::new(FakeSsh {
        answer: probe_ok(),
        destinations: Mutex::new(Vec::new()),
    });
    let mut app = remote_workspace_app_with(
        &scratch("local-sessions-5d"),
        &scratch("cache-sessions-5d"),
        ssh,
    );
    app.execute("sessions.open", Vec::new()).unwrap();
    if cfg!(target_os = "linux") {
        // Two listings: the share needs the time used between them.
        wait_until(&mut app, "the spinner's use was never shown", |app| {
            let screen = screen_text_sized(app, 220, 50);
            screen
                .lines()
                .find(|l| l.contains("spinner"))
                .is_some_and(|l| l.contains("% ") && l.contains("MiB"))
        });
    }
    app.execute(
        "sessions.job_rename",
        vec![spin.clone(), "busy".into(), "loop".into()],
    )
    .unwrap();
    wait_until(&mut app, "the new name was never listed", |app| {
        screen_text_sized(app, 220, 50).contains("busy loop")
    });
    assert_eq!(client.jobs(Some(mine)).unwrap()[0].name, "busy loop");

    // Closing the manager must keep job notices alive on its launcher.
    app.close_modal();
    app.execute("sessions.job_end", vec![spin.clone()]).unwrap();
    wait_until(&mut app, "the session launcher was never marked", |app| {
        screen_text_sized(app, 220, 50).contains("Session manager •1")
    });
    app.execute("sessions.open", Vec::new()).unwrap();
    wait_until(&mut app, "the mark never went", |app| {
        !screen_text_sized(app, 220, 50).contains("Session manager •")
    });

    // A host terminal: interrupted (the shell is back long before its `sleep 60` would end),
    // and taken from another viewer, who is told.
    let tmp = std::env::temp_dir().to_string_lossy().into_owned();
    let other =
        robotou_server::Client::connect(&robotou_server::Place::at(run.join("run"))).unwrap();
    let shown = other.attach("hs-shell", &tmp, "/bin/sh", 24, 80).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let shown = shown.clone();
        std::thread::spawn(move || {
            while let Ok(Some(incoming)) = shown.next() {
                let detached = matches!(incoming, robotou_server::Incoming::Detached);
                if tx.send(incoming).is_err() || detached {
                    return;
                }
            }
        });
    }
    let mut seen = String::new();
    let mut read_until = |what: &str| {
        let since = Instant::now();
        while !seen.contains(what) {
            let left = Duration::from_secs(10).saturating_sub(since.elapsed());
            match rx.recv_timeout(left) {
                Ok(robotou_server::Incoming::Output(bytes)) => {
                    seen.push_str(&String::from_utf8_lossy(&bytes));
                }
                Ok(robotou_server::Incoming::Detached) => seen.push_str("<detached>"),
                other => panic!("no {what:?}: {other:?}; saw {seen:?}"),
            }
        }
    };
    shown.input(b"sleep 60\r").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    app.execute("sessions.interrupt", vec!["host".into(), "hs-shell".into()])
        .unwrap();
    // (Typed before the Ctrl+C arrives, a line would be dropped with the sleep.)
    read_until("^C");
    shown.input(b"echo back-$((6*7))\r").unwrap();
    read_until("back-42");
    app.execute("sessions.detach", vec!["host".into(), "hs-shell".into()])
        .unwrap();
    read_until("<detached>");
    wait_until(&mut app, "the detach was never told", |app| {
        // Not in the status line: the interrupt's message may come after it.
        app.notices
            .history()
            .any(|n| n.text.contains("hs-shell: other terminals detached (1)"))
    });
    let listed = client.list().unwrap();
    assert!(
        listed
            .iter()
            .any(|s| s.name == "hs-shell" && s.clients == 0),
        "it runs on, shown nowhere: {listed:?}"
    );
}

fn fix_review_move_readme(app: &mut App) {
    start_rename(app, "README.md", "NOTES.md");
    wait_until(app, "unrelated move did not finish", |app| move_idle(app));
}

#[test]
fn fix_review_an_unrelated_move_cannot_erase_a_save_during_revert() {
    let (host, mut app) = test_workspace("fix-review-revert-move");
    let copy = open_main(&mut app);
    make_conflict_with_tree_upload(&mut app, &copy);
    host.fetch_started.store(false, Ordering::SeqCst);
    host.hold_fetches.store(true, Ordering::SeqCst);
    app.execute("remote.revert", Vec::new()).unwrap();
    wait_until(&mut app, "revert did not start", |_| {
        host.fetch_started.load(Ordering::SeqCst)
    });
    insert_and_save(&mut app, "LATEST SAVED TEXT\n");
    let saved = std::fs::read(&copy).unwrap();
    fix_review_move_readme(&mut app);
    host.hold_fetches.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    assert_eq!(std::fs::read(&copy).unwrap(), saved);
}

#[test]
fn fix_review_an_unrelated_move_cannot_erase_a_save_during_overwrite() {
    let (host, mut app) = test_workspace("fix-review-overwrite-move");
    let copy = open_main(&mut app);
    make_conflict_with_tree_upload(&mut app, &copy);
    host.store_started.store(false, Ordering::SeqCst);
    host.hold_saves.store(true, Ordering::SeqCst);
    app.execute("remote.overwrite", Vec::new()).unwrap();
    wait_until(&mut app, "overwrite did not read local bytes", |_| {
        host.store_started.load(Ordering::SeqCst)
    });
    insert_and_save(&mut app, "LATEST SAVED TEXT\n");
    let saved = std::fs::read(&copy).unwrap();
    fix_review_move_readme(&mut app);
    host.hold_saves.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.open_file(copy.clone());
    editor_text(&mut app, &copy);
    settle_files(&mut app);
    assert_eq!(std::fs::read(&copy).unwrap(), saved);
}

fn open_writable_database(app: &mut App, path: &str) -> PathBuf {
    let expected = app.files_root().join(path);
    app.execute("sql.connect", vec![path.into()]).unwrap();
    wait_until(app, "database did not open", |app| {
        sql_status(app).starts_with("Connected")
            && app
                .panes
                .values()
                .find(|pane| pane.kind() == robotou_core::PaneKind::Sql)
                .is_some_and(|pane| {
                    let state = pane.save_state();
                    state["path"].as_str().map(std::path::Path::new) == Some(&*expected)
                })
    });
    app.execute("sql.writable", Vec::new()).unwrap();
    confirm_sql_decision(app);
    wait_until(app, "writable database did not open", |app| {
        sql_status(app).starts_with("Connected")
    });
    expected
}

fn fix_review_writable_database(tag: &str) -> (App, Arc<DirFiles>, PathBuf) {
    let (host, mut app) = test_workspace(tag);
    make_database(&host.root.join("shop.db"));
    let copy = open_writable_database(&mut app, "shop.db");
    (app, host, copy)
}

fn start_held_delete(app: &mut App, host: &DirFiles, path: &std::path::Path) {
    host.remove_started.store(false, Ordering::SeqCst);
    host.hold_removes.store(true, Ordering::SeqCst);
    app.execute(
        "files.delete_now",
        vec![path.to_string_lossy().into_owned()],
    )
    .unwrap();
    wait_until(app, "delete did not start", |_| {
        host.remove_started.load(Ordering::SeqCst)
    });
}

fn sql_draft(app: &App) -> String {
    app.panes
        .values()
        .find(|pane| pane.kind() == robotou_core::PaneKind::Sql)
        .and_then(|pane| pane.save_state()["draft"].as_str().map(str::to_string))
        .unwrap_or_default()
}

fn fix_review_wait_committed(copy: &std::path::Path) {
    let start = Instant::now();
    while database_rows(copy) != 2 {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "SQL did not commit"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn committed_sql_write(tag: &str, sql: &str) -> (App, Arc<DirFiles>, PathBuf) {
    let (mut app, host, copy) = fix_review_writable_database(tag);
    let lock = robotou_sql::Database::open(&copy, robotou_sql::OpenMode::ReadWrite).unwrap();
    lock.execute("BEGIN IMMEDIATE", Arc::new(AtomicBool::new(false)))
        .unwrap();
    app.execute("sql.run_text", vec![sql.into()]).unwrap();
    app.tick();
    lock.execute("COMMIT", Arc::new(AtomicBool::new(false)))
        .unwrap();
    drop(lock);
    fix_review_wait_committed(&copy);
    (app, host, copy)
}

#[test]
fn sql_started_during_a_delete_is_refused() {
    let (mut app, host, copy) = fix_review_writable_database("verify-delete-sql");
    wait_until(&mut app, "database did not become idle", |app| {
        files_idle(app)
    });
    start_held_delete(&mut app, &host, &copy);

    let lock = robotou_sql::Database::open(&copy, robotou_sql::OpenMode::ReadWrite).unwrap();
    lock.execute("BEGIN IMMEDIATE", Arc::new(AtomicBool::new(false)))
        .unwrap();
    app.execute(
        "sql.run_text",
        vec!["INSERT INTO items VALUES ('NOT RUN DURING DELETE')".into()],
    )
    .unwrap();
    assert!(
        sql_status(&app).contains("database is being deleted on the host"),
        "{}",
        sql_status(&app)
    );

    host.hold_removes.store(false, Ordering::SeqCst);
    wait_until(&mut app, "delete never completed", |app| {
        state_of(app, "shop.db").is_none()
    });
    lock.execute("COMMIT", Arc::new(AtomicBool::new(false)))
        .unwrap();
    drop(lock);
    wait_until(&mut app, "SQL never became idle", |app| {
        app.panes
            .values()
            .all(|pane| pane.active_file_operations().is_empty())
    });

    assert_eq!(database_rows(&copy), 1);
    let (copies, problem) = crate::remote_files::Copies::load(&app.files_root());
    assert!(problem.is_none());
    assert_eq!(copies.not_on_host(), 0);
}

#[test]
fn sql_parameters_work_again_after_a_failed_delete_without_losing_draft_or_values() {
    let (mut app, host, copy) = fix_review_writable_database("sql-after-failed-delete");
    let sql = "INSERT INTO items VALUES (?1)";
    let value = "AFTER FAILED DELETE";
    app.execute("editor.insert_text", vec![sql.into()]).unwrap();
    app.execute("sql.execute", Vec::new()).unwrap();
    wait_until(&mut app, "parameter form did not open", |app| {
        screen_text(app).contains("Parameters")
    });
    type_text(&mut app, value);
    start_held_delete(&mut app, &host, &copy);

    press(&mut app, KeyCode::Enter);
    assert!(sql_status(&app).contains("database is being deleted on the host"));
    let shown = screen_text(&mut app);
    assert!(
        shown.contains("Parameters") && shown.contains(value),
        "{shown}"
    );
    assert_eq!(sql_draft(&app), sql);
    assert_eq!(database_rows(&copy), 1);

    host.fail_removes.store(true, Ordering::SeqCst);
    host.hold_removes.store(false, Ordering::SeqCst);
    wait_until(&mut app, "failed delete did not finish", |app| {
        files_idle(app)
    });

    press(&mut app, KeyCode::Enter);
    wait_until(
        &mut app,
        "SQL did not work after the failed delete",
        |app| sql_status(app).contains("1 changes"),
    );
    assert_eq!(database_rows(&copy), 2);
    assert_eq!(sql_draft(&app), sql);
}

#[test]
fn a_sql_batch_drops_its_rest_when_the_first_statement_ends_during_a_delete() {
    let (mut app, host, copy) = fix_review_writable_database("sql-batch-during-delete");
    host.remove_started.store(false, Ordering::SeqCst);
    host.hold_removes.store(true, Ordering::SeqCst);

    let sql = app
        .panes
        .iter()
        .find(|(_, pane)| pane.kind() == robotou_core::PaneKind::Sql)
        .map(|(id, _)| *id)
        .unwrap();
    let mut ctx = robotou_core::Ctx::new();
    assert!(app.panes.get_mut(&sql).unwrap().run_command(
        "sql.run_text",
        &["SELECT 1; INSERT INTO items VALUES ('MUST NOT RUN')".into()],
        &mut ctx,
    ));
    // The host operation can start before the app's next copy-operation sync.
    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Delete(copy.clone()));
    wait_until(&mut app, "delete did not start", |_| {
        host.remove_started.load(Ordering::SeqCst)
    });
    wait_until(
        &mut app,
        "the next batch statement was not refused",
        |app| sql_status(app).contains("Statement 2 of 2 not started"),
    );

    assert_eq!(database_rows(&copy), 1);
    host.hold_removes.store(false, Ordering::SeqCst);
    wait_until(&mut app, "delete did not finish", |app| files_idle(app));
}

#[test]
fn saving_sql_cell_edits_is_refused_during_a_delete() {
    let (mut app, host, copy) = fix_review_writable_database("sql-save-during-delete");
    app.execute("sql.data", vec!["items".into()]).unwrap();
    wait_until(&mut app, "table rows did not load", |app| {
        app.panes
            .values()
            .all(|pane| pane.active_file_operations().is_empty())
            && sql_status(app).contains("Enter: edit cell")
    });
    press(&mut app, KeyCode::Char('+'));
    press(&mut app, KeyCode::Enter);
    type_text(&mut app, "ink");
    press(&mut app, KeyCode::Enter);
    assert!(app
        .unsaved_files()
        .iter()
        .any(|file| file.contains("unsaved SQL edits")));

    start_held_delete(&mut app, &host, &copy);
    app.execute("sql.save", Vec::new()).unwrap();
    confirm_sql_decision(&mut app);

    assert!(
        sql_status(&app).contains("database is being deleted on the host"),
        "{}",
        sql_status(&app)
    );
    assert_eq!(database_rows(&copy), 1);
    assert!(app
        .unsaved_files()
        .iter()
        .any(|file| file.contains("unsaved SQL edits")));
    host.hold_removes.store(false, Ordering::SeqCst);
    wait_until(&mut app, "delete did not finish", |app| files_idle(app));
}

#[test]
fn deleting_one_database_does_not_block_sql_on_another() {
    let (host, mut app) = test_workspace("sql-delete-other-database");
    make_database(&host.root.join("shop.db"));
    make_database(&host.root.join("other.db"));
    let shop = open_writable_database(&mut app, "shop.db");
    let other = open_writable_database(&mut app, "other.db");
    start_held_delete(&mut app, &host, &shop);

    app.execute(
        "sql.run_text",
        vec!["INSERT INTO items VALUES ('OTHER DATABASE')".into()],
    )
    .unwrap();
    wait_until(&mut app, "SQL on the other database did not run", |app| {
        sql_status(app).contains("1 changes") && database_rows(&other) == 2
    });

    host.hold_removes.store(false, Ordering::SeqCst);
    wait_until(&mut app, "delete and save did not finish", |app| {
        files_idle(app)
    });
    assert_eq!(database_rows(&host.root.join("other.db")), 2);
}

#[test]
fn deleting_a_parent_folder_blocks_sql_on_its_database() {
    let host = new_host("sql-delete-parent");
    std::fs::create_dir_all(host.root.join("data")).unwrap();
    make_database(&host.root.join("data/shop.db"));
    let mut app = remote_workspace_app(
        &scratch("sql-delete-parent-local"),
        &scratch("sql-delete-parent-cache"),
    );
    let copy = open_writable_database(&mut app, "data/shop.db");
    let folder = app.files_root().join("data");
    start_held_delete(&mut app, &host, &folder);

    app.execute(
        "sql.run_text",
        vec!["INSERT INTO items VALUES ('MUST NOT RUN')".into()],
    )
    .unwrap();
    assert!(sql_status(&app).contains("database is being deleted on the host"));
    assert_eq!(database_rows(&copy), 1);

    host.hold_removes.store(false, Ordering::SeqCst);
    wait_until(&mut app, "delete did not finish", |app| files_idle(app));
}

#[test]
fn running_sql_refuses_a_delete_of_its_database() {
    let (mut app, host, copy) = fix_review_writable_database("sql-running-refuses-delete");
    let lock = robotou_sql::Database::open(&copy, robotou_sql::OpenMode::ReadWrite).unwrap();
    lock.execute("BEGIN IMMEDIATE", Arc::new(AtomicBool::new(false)))
        .unwrap();
    app.execute(
        "sql.run_text",
        vec!["INSERT INTO items VALUES ('RUNNING')".into()],
    )
    .unwrap();

    host.remove_started.store(false, Ordering::SeqCst);
    host.hold_removes.store(true, Ordering::SeqCst);
    app.execute(
        "files.delete_now",
        vec![copy.to_string_lossy().into_owned()],
    )
    .unwrap();
    let remove_started = host.remove_started.load(Ordering::SeqCst);
    host.hold_removes.store(false, Ordering::SeqCst);
    assert!(!remove_started, "the delete reached the host");
    assert!(message(&app).contains("wait for the operation to finish first"));

    lock.execute("COMMIT", Arc::new(AtomicBool::new(false)))
        .unwrap();
    drop(lock);
    wait_until(&mut app, "SQL did not finish", |app| {
        files_idle(app)
            && app
                .panes
                .values()
                .all(|pane| pane.active_file_operations().is_empty())
    });
}

fn fix_review_reopen_database(app: &mut App) {
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    settle(app);
    app.execute("sql.connect", vec!["shop.db".into()]).unwrap();
    wait_until(app, "database did not reopen", |app| {
        sql_status(app).starts_with("Connected")
    });
}

#[test]
fn fix_review_sql_disconnect_cannot_discard_an_already_committed_save() {
    let (mut app, host, copy) = committed_sql_write(
        "fix-review-sql-disconnect",
        "INSERT INTO items VALUES ('COMMITTED LOCALLY')",
    );
    assert_eq!(database_rows(&host.root.join("shop.db")), 1);
    app.execute("sql.disconnect", Vec::new()).unwrap();
    wait_until(&mut app, "SQL disconnect never finished", |app| {
        app.panes
            .values()
            .all(|pane| pane.active_file_operations().is_empty())
    });
    app.execute("pane.close", Vec::new()).unwrap();
    settle_files(&mut app);
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none());
    fix_review_reopen_database(&mut app);
    assert_eq!(database_rows(&copy), 2);
}

#[test]
fn fix_review_an_editor_copy_refuses_remote_close_until_it_is_closed() {
    let (_, mut app) = test_workspace("fix-review-editor-after-close");
    open_main(&mut app);

    app.remote.open_files = open_host_files_at_any_root;
    app.remote_open_at("dev", Some("/home/deb/other".into()));
    settle(&mut app);
    assert_eq!(app.remote.workspace.as_ref().unwrap().root, "/home/deb/p");
    app.execute("ssh.connect", vec!["someone@elsewhere".into()])
        .unwrap();
    assert_eq!(
        app.remote.connection.as_ref().unwrap().destination(),
        "deb@dev"
    );
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_some());
    assert!(message(&app).contains("src/main.rs"));

    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none());
}

#[test]
fn fix_review_a_sql_copy_refuses_remote_close_until_its_tab_is_closed() {
    let (mut app, _, _) = fix_review_writable_database("fix-review-sql-after-close");
    app.execute("sql.disconnect", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_some());
    assert!(message(&app).contains("shop.db"));
    app.execute("pane.close", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none());
}

#[test]
fn final_review_revert_cannot_erase_a_newer_save_from_a_dotdot_editor_path() {
    let (host, mut app) = test_workspace("review-revert-alias");
    let root = app.files_root();
    let copy = open_main(&mut app);
    make_conflict_with_tree_upload(&mut app, &copy);
    app.execute("editor.close_tab", Vec::new()).unwrap();

    let alias = root.join("src/../src/main.rs");
    app.open_file(alias.clone());
    editor_text(&mut app, &alias);
    host.fetch_started.store(false, Ordering::SeqCst);
    host.hold_fetches.store(true, Ordering::SeqCst);
    app.execute("remote.revert", Vec::new()).unwrap();
    wait_until(&mut app, "revert never started", |_| {
        host.fetch_started.load(Ordering::SeqCst)
    });
    insert_and_save(&mut app, "NEWER SAVE THROUGH DOTDOT\n");
    let saved = std::fs::read(&copy).unwrap();
    host.hold_fetches.store(false, Ordering::SeqCst);
    settle_files(&mut app);
    assert_eq!(std::fs::read(&copy).unwrap(), saved);
}

fn cancel_sql_batch_after_first_commit(command: &str) {
    let (mut app, host, copy) = committed_sql_write(
        command,
        "INSERT INTO items VALUES ('FIRST COMMITTED'); DELETE FROM items;",
    );
    let close = app.execute(command, Vec::new());
    if command == "pane.close" {
        assert!(format!("{:#}", close.unwrap_err()).contains("wait for the operation"));
    } else {
        close.unwrap();
    }
    wait_until(&mut app, "SQL cancellation never finished", |app| {
        app.panes
            .values()
            .all(|pane| pane.active_file_operations().is_empty())
    });
    settle_files(&mut app);
    assert_eq!(
        database_rows(&copy),
        2,
        "the queued DELETE ran after {command}"
    );
    assert_eq!(database_rows(&host.root.join("shop.db")), 2);
}

#[test]
fn final_review_disconnect_drops_the_unstarted_rest_of_a_sql_batch() {
    cancel_sql_batch_after_first_commit("sql.disconnect");
}

#[test]
fn final_review_cancel_drops_the_unstarted_rest_of_a_sql_batch() {
    cancel_sql_batch_after_first_commit("sql.cancel");
}

#[test]
fn final_review_closing_the_sql_tab_drops_the_unstarted_rest_of_a_batch() {
    cancel_sql_batch_after_first_commit("pane.close");
}

#[test]
fn overlapping_same_host_workspace_refuses_an_unsent_parent_copy() {
    let (host, mut app) = test_workspace("review-overlapping-workspace");
    let copy = open_main(&mut app);
    host.offline.store(true, Ordering::SeqCst);
    insert_and_save(&mut app, "SAVED WHILE OFFLINE\n");
    settle_files(&mut app);
    let saved = std::fs::read(&copy).unwrap();
    app.execute("editor.close_tab", Vec::new()).unwrap();

    host.offline.store(false, Ordering::SeqCst);
    app.remote.open_files = open_host_subfolder;
    for (root, why) in [
        ("/home/deb/p/src", "overlap"),
        ("/home/deb/p/./src", "overlap"),
        ("/home/deb/p/../src", "without .."),
    ] {
        app.remote_open_at("dev", Some(root.into()));
        settle(&mut app);
        assert_eq!(app.remote.workspace.as_ref().unwrap().root, "/home/deb/p");
        assert!(message(&app).contains(why), "{root}: {}", message(&app));
        assert_eq!(std::fs::read(&copy).unwrap(), saved);
    }
}

#[test]
fn a_workspace_with_unsent_files_opens_again_next_to_a_clean_overlapping_one() {
    let (host, mut app) = test_workspace("overlap-way-out");
    app.execute("remote.close", Vec::new()).unwrap();
    app.remote.open_files = open_host_subfolder;
    app.remote_open_at("dev", Some("/home/deb/p/src".into()));
    settle(&mut app);
    app.execute("remote.close", Vec::new()).unwrap();

    app.remote.open_files = open_host_files;
    app.remote_open_at("dev", Some("/home/deb/p".into()));
    settle(&mut app);
    let copy = open_main(&mut app);
    host.offline.store(true, Ordering::SeqCst);
    insert_and_save(&mut app, "SAVED WHILE OFFLINE\n");
    settle_files(&mut app);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    host.offline.store(false, Ordering::SeqCst);

    app.remote_open_at("dev", Some("/home/deb/p".into()));
    settle(&mut app);
    assert!(app.remote.workspace.is_some(), "{}", message(&app));
    open_copy(&mut app, &copy);
    app.execute("remote.push", Vec::new()).unwrap();
    settle_files(&mut app);
    assert!(host_text(&host, "src/main.rs").starts_with("SAVED WHILE OFFLINE\n"));
}

#[test]
fn overlapping_parent_workspace_refuses_a_conflicting_child_copy() {
    let (host, mut app) = test_workspace("review-overlapping-parent");
    app.execute("remote.close", Vec::new()).unwrap();
    app.remote.open_files = open_host_subfolder;
    app.remote_open_at("dev", Some("/home/deb/p/src".into()));
    settle(&mut app);

    let copy = app.files_root().join("main.rs");
    open_copy(&mut app, &copy);
    std::fs::write(host.root.join("src/main.rs"), "CHANGED ON HOST\n").unwrap();
    insert_and_save(&mut app, "CONFLICTING COPY\n");
    settle_files(&mut app);
    assert!(matches!(
        state_of(&app, "main.rs"),
        Some(crate::remote_files::CopyState::Conflict { .. })
    ));
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();

    app.remote.open_files = open_host_files;
    app.remote_open_at("dev", Some("/home/deb/p".into()));
    settle(&mut app);
    assert!(app.remote.workspace.is_none());
    assert!(message(&app).contains("/home/deb/p/src"));
    assert!(std::fs::read_to_string(copy)
        .unwrap()
        .starts_with("CONFLICTING COPY"));
}

#[test]
fn a_committed_sql_result_blocks_pane_close_until_it_is_journaled() {
    let (mut app, host, _) = committed_sql_write(
        "sql-pane-close-committed",
        "INSERT INTO items VALUES ('COMMITTED BEFORE PANE CLOSE')",
    );
    let sql_id = app.focused_id();
    assert_eq!(app.panes[&sql_id].kind(), robotou_core::PaneKind::Sql);
    assert!(app.execute("pane.close", Vec::new()).is_err());
    assert!(app.panes.contains_key(&sql_id));
    wait_until(&mut app, "committed SQL result was not saved", |app| {
        files_idle(app) && database_rows(&host.root.join("shop.db")) == 2
    });
    app.execute("pane.close", Vec::new()).unwrap();
    assert!(!app.panes.contains_key(&sql_id));
}

#[test]
fn being_asked_about_unsaved_files_does_not_stop_running_sql() {
    for command in ["app.quit", "workspace.open"] {
        let (mut app, _, copy) = fix_review_writable_database(&format!("ask-sql-{command}"));
        let sql = "INSERT INTO items VALUES ('ONE'); INSERT INTO items VALUES ('TWO');";
        let local = scratch(&format!("ask-sql-{command}-local")).join("notes.txt");
        std::fs::write(&local, "notes\n").unwrap();
        app.open_file(local);
        app.execute("editor.insert_text", vec!["typed ".into()])
            .unwrap();
        assert!(!app.unsaved_files().is_empty());
        let lock = robotou_sql::Database::open(&copy, robotou_sql::OpenMode::ReadWrite).unwrap();
        lock.execute("BEGIN IMMEDIATE", Arc::new(AtomicBool::new(false)))
            .unwrap();
        app.execute("sql.run_text", vec![sql.into()]).unwrap();
        let args = match command {
            "app.quit" => Vec::new(),
            _ => vec![scratch("ask-sql-other").to_string_lossy().into_owned()],
        };
        app.execute(command, args).unwrap();
        assert!(!app.quit);
        lock.execute("COMMIT", Arc::new(AtomicBool::new(false)))
            .unwrap();
        wait_until(&mut app, "the SQL was stopped", |app| {
            files_idle(app)
                && app
                    .panes
                    .values()
                    .all(|pane| pane.active_file_operations().is_empty())
        });
        assert_eq!(database_rows(&copy), 3, "{command}");
    }
}

#[test]
fn a_refused_load_or_switch_does_not_stop_running_sql() {
    let missing = "no-such-session-47014589".to_string();
    for (command, remote) in [
        ("session.load", false),
        ("session.load", true),
        ("workspace.open", true),
    ] {
        let tag = format!("refused-sql-{command}-{remote}");
        let (mut app, _, host_copy) = fix_review_writable_database(&tag);
        let copy = if remote {
            host_copy
        } else {
            let root = scratch(&format!("{tag}-local"));
            let copy = root.join("shop.db");
            make_database(&copy);
            app = App::new_with_root(&root);
            app.execute("sql.connect", vec![copy.to_string_lossy().into_owned()])
                .unwrap();
            wait_until(&mut app, "the database did not open", |app| {
                sql_status(app).starts_with("Connected")
            });
            app.execute("sql.writable", Vec::new()).unwrap();
            confirm_sql_decision(&mut app);
            wait_until(&mut app, "the database is not writable", |app| {
                sql_status(app).starts_with("Connected")
            });
            copy
        };
        let lock = robotou_sql::Database::open(&copy, robotou_sql::OpenMode::ReadWrite).unwrap();
        lock.execute("BEGIN IMMEDIATE", Arc::new(AtomicBool::new(false)))
            .unwrap();
        let sql = "INSERT INTO items VALUES ('ONE'); INSERT INTO items VALUES ('TWO');";
        app.execute("sql.run_text", vec![sql.into()]).unwrap();
        let args = match command {
            "session.load" => vec![missing.clone()],
            _ => vec![scratch("refused-sql-other").to_string_lossy().into_owned()],
        };
        // Refused with an error or a message.
        let result = app.execute(command, args);
        assert!(remote || result.is_err());
        assert!(!app.quit);
        lock.execute("COMMIT", Arc::new(AtomicBool::new(false)))
            .unwrap();
        wait_until(&mut app, "the SQL never finished", |app| {
            app.panes
                .values()
                .all(|pane| pane.active_file_operations().is_empty())
        });
        assert_eq!(database_rows(&copy), 3, "{command}, remote: {remote}");
    }
}

#[test]
fn app_quit_waits_for_a_committed_sql_result_then_keeps_the_journal() {
    let (mut app, host, _) = committed_sql_write(
        "sql-quit-committed",
        "INSERT INTO items VALUES ('COMMITTED BEFORE QUIT')",
    );
    confirm_quit(&mut app);
    assert!(!app.quit);
    wait_until(&mut app, "committed SQL result was not saved", |app| {
        files_idle(app) && database_rows(&host.root.join("shop.db")) == 2
    });
    confirm_quit(&mut app);
    assert!(app.quit);
}

#[test]
fn download_refuses_every_host_cache_in_robotous_data_folder() {
    let (host, mut app) = test_workspace("review-download-data-folder");
    let root = app.files_root();
    host.fetch_started.store(false, Ordering::SeqCst);
    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Download {
        source: root.join("README.md"),
        target: app
            .remote
            .cache_base
            .as_ref()
            .unwrap()
            .join("another-host/project/README.md"),
        overwrite: true,
    });
    assert!(message(&app).contains("data folder"));
    assert!(!host.fetch_started.load(Ordering::SeqCst));
}

#[test]
fn download_refuses_all_of_robotous_data_folder() {
    let (host, mut app) = test_workspace("review-download-own-data");
    let Some(data) = robotou_core::config::data_dir() else {
        return;
    };
    host.fetch_started.store(false, Ordering::SeqCst);
    // The folder does not exist, so that a failure of this test writes nothing there.
    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Download {
        source: app.files_root().join("README.md"),
        target: data.join("no-such-folder-of-a-test/README.md"),
        overwrite: true,
    });
    assert!(message(&app).contains("data folder"), "{}", message(&app));
    assert!(!host.fetch_started.load(Ordering::SeqCst));
}

#[cfg(unix)]
#[test]
fn upload_reads_the_file_the_typed_path_names_through_a_link() {
    let (host, mut app) = test_workspace("review-upload-parent-link");
    let outside = scratch("review-upload-parent-link-outside");
    let real = scratch("review-upload-parent-link-real");
    std::fs::create_dir_all(real.join("child")).unwrap();
    std::os::unix::fs::symlink(real.join("child"), outside.join("link")).unwrap();
    std::fs::write(real.join("README.md"), "THE CHOSEN SOURCE\r\n").unwrap();
    std::fs::write(outside.join("README.md"), "UNRELATED\n").unwrap();
    let source = outside.join("link/../README.md");
    app.execute("panel.toggle_files", Vec::new()).unwrap();
    wait_until(&mut app, "the host tree did not appear", |app| {
        crate::tests::screen(app).contains("README.md")
    });
    app.execute(
        "files.upload",
        vec!["--overwrite".into(), source.to_string_lossy().into_owned()],
    )
    .unwrap();
    wait_until(&mut app, "the upload did not finish", |app| {
        files_idle(app) && !app.transfer_running()
    });
    assert_eq!(
        std::fs::read_to_string(host.root.join("README.md")).unwrap(),
        "THE CHOSEN SOURCE\r\n"
    );
}

#[cfg(unix)]
#[test]
fn download_never_writes_through_a_symlinked_destination_parent() {
    let (host, mut app) = test_workspace("review-download-any-symlink");
    let destination = scratch("review-download-any-symlink-destination");
    let real = destination.join("real");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, destination.join("alias")).unwrap();
    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Download {
        source: app.files_root().join("README.md"),
        target: destination.join("alias/child/README.md"),
        overwrite: true,
    });
    wait_until(
        &mut app,
        "the linked-destination refusal did not finish",
        |app| !app.transfer_running(),
    );
    assert!(!real.join("child/README.md").exists());
    assert_eq!(
        std::fs::read_to_string(host.root.join("README.md")).unwrap(),
        "remote readme\n"
    );
}

#[cfg(unix)]
#[test]
fn coordinator_download_resolves_a_typed_linked_parent_once() {
    use robotou_core::{
        Request, TransferCollisionPolicy, TransferDestinationIntent, TransferOperation,
        TransferRequest, TransferRequestId,
    };

    let (_host, mut app) = test_workspace("review-download-linked-parent-coordinator");
    let destination = scratch("review-download-linked-parent-coordinator-destination");
    let real = destination.join("real");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, destination.join("alias")).unwrap();
    app.process_requests(vec![Request::StartTransfer(TransferRequest {
        id: TransferRequestId(9001),
        workspace_generation: app.workspace_generation,
        mark_generation: None,
        collision_policy: TransferCollisionPolicy::Ask,
        operation: TransferOperation::Download {
            sources: vec![robotou_core::workspace_fs::RelPath::parse("README.md").unwrap()],
            destination: destination.join("alias/child"),
            intent: TransferDestinationIntent::Container,
        },
    })]);
    wait_until(
        &mut app,
        "the linked-parent download did not finish",
        |app| !app.transfer_running(),
    );
    assert_eq!(
        std::fs::read_to_string(real.join("child/README.md")).unwrap(),
        "remote readme\n"
    );
}

#[cfg(unix)]
#[test]
fn upload_follows_a_typed_root_file_link_once() {
    let (host, mut app) = test_workspace("review-upload-root-link");
    let source = scratch("review-upload-root-link-source");
    let real = source.join("real.txt");
    std::fs::write(&real, "THE LINK TARGET\n").unwrap();
    let selected = source.join("README.md");
    std::os::unix::fs::symlink(&real, &selected).unwrap();
    app.execute("panel.toggle_files", Vec::new()).unwrap();
    wait_until(&mut app, "the host tree did not appear", |app| {
        crate::tests::screen(app).contains("README.md")
    });
    app.execute(
        "files.upload",
        vec![
            "--overwrite".into(),
            selected.to_string_lossy().into_owned(),
        ],
    )
    .unwrap();
    wait_until(&mut app, "the linked-root upload did not finish", |app| {
        files_idle(app) && !app.transfer_running()
    });
    assert_eq!(
        std::fs::read_to_string(host.root.join("README.md")).unwrap(),
        "THE LINK TARGET\n"
    );
}

#[cfg(unix)]
#[test]
fn download_refuses_a_cache_copy_through_a_symlink_directory() {
    let (host, mut app) = test_workspace("review-download-symlink");
    let root = app.files_root();
    let alias = scratch("review-symlink-alias").join("project");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    host.fetch_started.store(false, Ordering::SeqCst);
    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Download {
        source: root.join("README.md"),
        target: alias.join("not-yet/README.md"),
        overwrite: true,
    });
    assert!(message(&app).contains("data folder"));
    assert!(!host.fetch_started.load(Ordering::SeqCst));
}

#[test]
fn fix_review_an_uncached_offline_agent_read_answers_and_releases_its_hold() {
    let (host, mut app) = test_workspace("fix-review-agent-offline");
    host.offline.store(true, Ordering::SeqCst);
    let (ok, _) = agent_call(
        &mut app,
        "read_file",
        serde_json::json!({"path":"README.md"}),
    );
    assert!(!ok);
    app.execute("remote.close", Vec::new()).unwrap();
    assert!(app.remote.workspace.is_none());
}

#[test]
fn fix_review_a_download_cannot_erase_a_newer_save_via_a_dotdot_cache_path() {
    let (host, mut app) = test_workspace("fix-review-download-alias");
    let root = app.files_root();
    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Download {
        source: root.join("README.md"),
        target: root.join("src/../src/main.rs"),
        overwrite: true,
    });
    assert!(message(&app).contains("not downloaded"));
    assert!(!host.fetch_started.load(Ordering::SeqCst));
}

#[cfg(unix)]
#[test]
fn download_resolves_a_symlink_before_a_following_parent_component() {
    let (_, mut app) = test_workspace("review-download-parent-link");
    let copy = open_main(&mut app);
    let outside = scratch("review-download-parent-link-outside");
    let alias = outside.join("link");
    std::os::unix::fs::symlink(copy.parent().unwrap(), &alias).unwrap();
    let unrelated = outside.join("README.md");
    std::fs::write(&unrelated, "UNRELATED LOCAL TEXT\n").unwrap();
    let target = alias.join("../README.md");
    app.remote_workspace_file_operation(robotou_core::WorkspaceFileOperation::Download {
        source: app.files_root().join("README.md"),
        target,
        overwrite: true,
    });
    settle_files(&mut app);

    assert_eq!(
        std::fs::read_to_string(unrelated).unwrap(),
        "UNRELATED LOCAL TEXT\n"
    );
    assert!(message(&app).contains("not downloaded"));
}

#[test]
fn closing_a_disconnected_database_panel_releases_its_remote_copy() {
    let (host, mut app) = test_workspace("review-panel-close");
    make_database(&host.root.join("shop.db"));
    app.execute("panel.toggle_db", Vec::new()).unwrap();
    app.execute("sql.connect", vec!["shop.db".into()]).unwrap();
    wait_until(&mut app, "database panel did not open", |app| {
        let panel = app.panes.get(&app.docks.db).unwrap();
        panel.sql_snapshot().is_some() && panel.active_file_operations().is_empty()
    });

    app.execute("sql.disconnect", Vec::new()).unwrap();
    app.execute("pane.close", Vec::new()).unwrap();
    assert_eq!(app.modal, None, "closing the panel closes the box");
    app.execute("remote.close", Vec::new()).unwrap();

    assert!(app.remote.workspace.is_none(), "{}", message(&app));
}

#[test]
fn an_overlapping_legacy_journal_is_found_without_the_workspace_index() {
    let (host, mut app) = test_workspace("review-legacy-journal");
    let copy = open_main(&mut app);
    host.offline.store(true, Ordering::SeqCst);
    insert_and_save(&mut app, "SAVED BY THE PREVIOUS VERSION\n");
    settle_files(&mut app);
    let saved = std::fs::read(&copy).unwrap();
    app.execute("editor.close_tab", Vec::new()).unwrap();
    app.execute("remote.close", Vec::new()).unwrap();
    let index = app
        .remote
        .cache_base
        .as_ref()
        .unwrap()
        .join(".robotou-workspaces.json");
    std::fs::remove_file(index).unwrap();

    host.offline.store(false, Ordering::SeqCst);
    app.remote.open_files = open_host_subfolder;
    app.remote_open_at("dev", Some("/home/deb/p/src".into()));
    settle(&mut app);

    assert!(app.remote.workspace.is_none(), "{}", message(&app));
    assert!(message(&app).contains("/home/deb/p"));
    assert_eq!(std::fs::read(copy).unwrap(), saved);
}

#[test]
fn an_aliased_remote_editor_follows_its_moved_copy() {
    let (host, mut app) = test_workspace("review-move-editor-alias");
    let copy = open_main(&mut app);
    host.offline.store(true, Ordering::SeqCst);
    insert_and_save(&mut app, "SAVED OFFLINE\n");
    settle_files(&mut app);
    app.execute("editor.close_tab", Vec::new()).unwrap();
    let alias = app.files_root().join("src/../src/main.rs");
    open_copy(&mut app, &alias);

    host.offline.store(false, Ordering::SeqCst);
    start_rename(&mut app, "src", "code");
    wait_until(&mut app, "move did not settle", |app| files_idle(app));

    let moved = app.files_root().join("code/main.rs");
    assert!(!copy.exists());
    assert!(is_open(&app, &moved));
}

fn focused_status(app: &App) -> String {
    app.panes[&app.focused_id()].status().unwrap_or_default()
}

/// Opens another SQL tab on `path` and makes it writable.
fn open_writable_console(app: &mut App, path: &std::path::Path) {
    app.execute(
        "sql.open_console",
        vec![path.to_string_lossy().into_owned()],
    )
    .unwrap();
    wait_until(app, "console did not open", |app| {
        focused_status(app).starts_with("Connected")
    });
    app.execute("sql.writable", Vec::new()).unwrap();
    confirm_sql_decision(app);
    wait_until(app, "console did not become writable", |app| {
        focused_status(app).starts_with("Connected")
    });
}

fn assert_sql_refused_during_delete(app: &mut App, host: &DirFiles, copy: &std::path::Path) {
    app.execute(
        "sql.run_text",
        vec!["INSERT INTO items VALUES ('MUST NOT RUN')".into()],
    )
    .unwrap();
    let status = focused_status(app);
    host.hold_removes.store(false, Ordering::SeqCst);
    wait_until(app, "delete did not finish", |app| files_idle(app));
    assert!(
        status.contains("database is being deleted on the host"),
        "{status}"
    );
    assert_eq!(database_rows(copy), 1);
}

#[test]
fn a_console_opened_during_a_delete_refuses_sql_too() {
    let (mut app, host, copy) = fix_review_writable_database("sql-delete-new-console");
    start_held_delete(&mut app, &host, &copy);
    open_writable_console(&mut app, &copy);
    assert_sql_refused_during_delete(&mut app, &host, &copy);
}

#[cfg(unix)]
#[test]
fn a_console_under_the_resolved_cache_name_refuses_sql_during_a_delete() {
    let host = new_host("sql-delete-resolved");
    make_database(&host.root.join("shop.db"));
    let cache = linked_cache("sql-delete-resolved");
    let mut app = remote_workspace_app(&scratch("sql-delete-resolved-local"), &cache);
    let copy = open_writable_database(&mut app, "shop.db");
    let real = copy.canonicalize().unwrap();
    assert_ne!(copy, real);
    open_writable_console(&mut app, &real);
    start_held_delete(&mut app, &host, &copy);
    assert_sql_refused_during_delete(&mut app, &host, &copy);
}

static AUTO_UPDATES: AtomicUsize = AtomicUsize::new(0);
static LEFT_ALONE_INSTALLS: AtomicUsize = AtomicUsize::new(0);

/// An app whose host's server was built from `old` while the latest stable release is `new1234`, and
/// runs `terminals` terminals.
fn app_with_an_older_server(tag: &str, busy: bool) -> App {
    new_host(tag);
    let (mut app, _) = app_with(probe_ok());
    app.remote.open_files = open_host_files;
    app.remote.cache_base = Some(scratch(&format!("{tag}-cache")));
    app.remote.linker = Some(Arc::new(|_, _, _| Ok(Some(unreachable_link()))));
    app.remote.deploy.auto = crate::update::ServerUpdates::Always;
    app.remote.deploy.host_commit = |_| Some("old".into());
    app.remote.deploy.latest = |_| Ok(("new1234abcdef".into(), "new1234".into()));
    app.remote.deploy.host_terminals = if busy { |_| Some(2) } else { |_| Some(0) };
    app.remote.deploy.install = |job, _, _, _| {
        assert!(job.upgrade, "the server there is replaced");
        AUTO_UPDATES.fetch_add(1, Ordering::SeqCst);
        Ok("/home/deb/.robotou/bin/robotou (new1234)".into())
    };
    app
}

/// Upgrades made by the asking test (apart from the other tests' count).
static ASKED_UPDATES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[test]
fn an_old_running_server_with_the_current_binary_on_disk_never_installs_or_prompts() {
    let mut app = app_with_an_older_server("already-installed", false);
    app.remote.transport = Arc::new(FakeSsh {
        answer: probe_report("server=/home/deb/.robotou/bin/robotou\nrobotou 0.10.5 (f3eec31)\n"),
        destinations: Mutex::new(Vec::new()),
    });
    app.remote.deploy.latest = |_| Ok(("f3eec31abced".into(), "f3eec31".into()));
    app.remote.deploy.host_terminals = |_| Some(0);
    app.remote.deploy.install = |_, _, _, _| panic!("installed twice");
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(
        &mut app,
        "workspace should open without installing",
        |app| app.remote.workspace.is_some(),
    );
    assert!(!matches!(app.mode, crate::modes::Mode::Confirm(_)));
    let robotou_remote::ConnectionState::Connected(caps) =
        app.remote.connection.as_ref().unwrap().state()
    else {
        panic!()
    };
    assert_eq!(caps.installed.as_ref().unwrap().version, "0.10.5");
}

#[cfg(unix)]
#[test]
fn safe_restart_requires_confirmation_and_the_same_workspace() {
    let (_link, client, _run, _server) = host_with_server("safe-restart");
    let ssh = Arc::new(FakeSsh {
        answer: probe_report("server=/home/deb/.robotou/bin/robotou\nrobotou 0.10.5 (f3eec31)\n"),
        destinations: Mutex::new(Vec::new()),
    });
    let mut app =
        remote_workspace_app_with(&scratch("restart-local"), &scratch("restart-cache"), ssh);
    app.execute("sessions.open", vec![]).unwrap();
    wait_until(&mut app, "missing server row", |app| {
        screen_text_sized(app, 220, 50).contains("Safe restart")
    });
    let screen = screen_text_sized(&mut app, 220, 50);
    assert!(
        screen.contains("Installed 0.10.5") && screen.contains("connections"),
        "{screen}"
    );
    press(&mut app, KeyCode::Char('u'));
    assert!(crate::confirm::asked(&app).contains("including detached"));
    app.answer_confirm(false);
    assert!(!client.lifecycle(false).unwrap().restarting);
    press(&mut app, KeyCode::Char('u'));
    app.workspace_generation += 1;
    app.answer_confirm(true);
    assert!(!client.lifecycle(false).unwrap().restarting);
    app.workspace_generation -= 1;
    press(&mut app, KeyCode::Char('u'));
    app.answer_confirm(true);
    wait_until(&mut app, "restart not scheduled", |_| {
        client.lifecycle(false).unwrap().restarting
    });
}

#[test]
fn server_upgrade_keeps_the_existing_link_and_sends_no_stop_or_reprobe() {
    let (mut app, transport) = app_with(probe_report("server=/home/deb/.robotou/bin/robotou\n"));
    app.remote.linker = Some(Arc::new(|_, _, _| Ok(Some(unreachable_link()))));
    app.execute("ssh.connect", vec!["deb@dev".into()]).unwrap();
    settle(&mut app);
    let count = transport.destinations.lock().unwrap().len();
    let link = app.remote.connection.as_ref().unwrap().link().unwrap();
    let generation = link.generation();
    app.remote.deploy.install = |job, _, _, _| {
        assert!(job.upgrade);
        Ok("updated".into())
    };
    app.execute("remote.server_install", Vec::new()).unwrap();
    app.answer_confirm(true);
    wait_for_message(&mut app, "Server updated on disk");
    let conn = app.remote.connection.as_ref().unwrap();
    assert!(matches!(
        conn.state(),
        robotou_remote::ConnectionState::Connected(_)
    ));
    assert!(Arc::ptr_eq(&link, &conn.link().unwrap()));
    assert_eq!(generation, link.generation());
    assert_eq!(count, transport.destinations.lock().unwrap().len());
}

#[test]
fn after_connecting_an_older_server_is_offered_in_the_box_and_updated_once_agreed() {
    // `[update] server = "ask"`, the default: the folder opens and the box asks; nothing is
    // downloaded until the user agrees.
    let before = ASKED_UPDATES.load(Ordering::SeqCst);
    let mut app = app_with_an_older_server("ask-update", false);
    app.remote.deploy.auto = crate::update::ServerUpdates::Ask;
    app.remote.deploy.install = |_, _, _, _| {
        ASKED_UPDATES.fetch_add(1, Ordering::SeqCst);
        Ok("/home/deb/.robotou/bin/robotou (new1234)".into())
    };
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(&mut app, "the folder did not open", |app| {
        app.remote.workspace.is_some()
    });
    let asked = crate::confirm::asked(&app);
    assert!(
        asked.contains("Upgrade the robotou server on deb@dev?"),
        "{asked}"
    );
    assert_eq!(
        ASKED_UPDATES.load(Ordering::SeqCst),
        before,
        "not before agreeing"
    );
    press(&mut app, KeyCode::Char('y'));
    wait_until(&mut app, "the upgrade did not run", |_| {
        ASKED_UPDATES.load(Ordering::SeqCst) == before + 1
    });

    // Said no: nothing happens, and it is not asked again in this run.
    let before = ASKED_UPDATES.load(Ordering::SeqCst);
    let mut app = app_with_an_older_server("ask-update-no", true);
    app.remote.deploy.auto = crate::update::ServerUpdates::Ask;
    app.remote.deploy.install = |_, _, _, _| {
        ASKED_UPDATES.fetch_add(1, Ordering::SeqCst);
        Ok("/home/deb/.robotou/bin/robotou (new1234)".into())
    };
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(&mut app, "the folder did not open", |app| {
        app.remote.workspace.is_some()
    });
    assert!(crate::confirm::asked(&app).contains("Existing sessions keep running"));
    press(&mut app, KeyCode::Char('n'));
    app.execute("remote.close", Vec::new()).unwrap();
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(&mut app, "the folder did not open again", |app| {
        app.remote.workspace.is_some()
    });
    assert!(matches!(app.mode, Mode::Normal), "asked once per run");
    assert_eq!(ASKED_UPDATES.load(Ordering::SeqCst), before);
}

#[test]
fn after_connecting_an_older_idle_server_is_updated_and_a_busy_one_offered() {
    // Idle: updated without a question, then the folder opens; once per host and run.
    let before = AUTO_UPDATES.load(Ordering::SeqCst);
    let mut app = app_with_an_older_server("auto-update-idle", false);
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(&mut app, "the folder did not open", |app| {
        app.remote.workspace.is_some()
    });
    assert_eq!(AUTO_UPDATES.load(Ordering::SeqCst), before + 1);
    assert!(matches!(app.mode, Mode::Normal), "nothing was asked");
    app.execute("remote.close", Vec::new()).unwrap();
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(&mut app, "the folder did not open again", |app| {
        app.remote.workspace.is_some()
    });
    assert_eq!(
        AUTO_UPDATES.load(Ordering::SeqCst),
        before + 1,
        "checked once"
    );

    // Busy: its terminals stay; the folder opens and the update is offered.
    let before = AUTO_UPDATES.load(Ordering::SeqCst);
    let mut app = app_with_an_older_server("auto-update-busy", true);
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    let mut offered = String::new();
    wait_until(&mut app, "the folder did not open", |app| {
        if message(app).contains("new1234") {
            offered = message(app);
        }
        app.remote.workspace.is_some()
    });
    assert_eq!(AUTO_UPDATES.load(Ordering::SeqCst), before);
    assert!(
        offered.contains("2 terminals") && offered.contains("remote server install"),
        "{offered}"
    );

    // `[update] server = false`: left alone.
    let mut app = app_with_an_older_server("auto-update-off", false);
    app.remote.deploy.auto = crate::update::ServerUpdates::Never;
    app.execute("remote.open", vec!["dev".into()]).unwrap();
    wait_until(&mut app, "the folder did not open", |app| {
        app.remote.workspace.is_some()
    });
    assert_eq!(AUTO_UPDATES.load(Ordering::SeqCst), before);
}

#[test]
fn a_server_built_from_the_latest_release_or_locally_is_left_alone() {
    let newest: crate::remote_server::HostCommit = |_| Some("new1234abcdef".to_string());
    let local: crate::remote_server::HostCommit = |_| None;
    for host in [newest, local] {
        let mut app = app_with_an_older_server("auto-update-current", false);
        app.remote.deploy.host_commit = host;
        app.remote.deploy.install = |_, _, _, _| {
            LEFT_ALONE_INSTALLS.fetch_add(1, Ordering::SeqCst);
            Ok(String::new())
        };
        app.execute("remote.open", vec!["dev".into()]).unwrap();
        wait_until(&mut app, "the folder did not open", |app| {
            app.remote.workspace.is_some()
        });
        assert_eq!(LEFT_ALONE_INSTALLS.load(Ordering::SeqCst), 0);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn connected_workspace_draws_server_disk_and_does_not_reuse_it_after_a_root_change() {
    let (_daemon, link) = crate::agent_remote::server_for_tests();
    link.client().unwrap();
    let (host, mut app) = test_workspace("live-remote-metrics");
    *host.link.lock().unwrap() = Some(link);
    let poll = |app: &mut App, path: &std::path::Path| {
        app.remote.workspace.as_mut().unwrap().root = path.to_string_lossy().into_owned();
        app.poll_host_metrics();
        let start = Instant::now();
        while app.metrics.snapshot.is_none() {
            assert!(start.elapsed() < Duration::from_secs(5), "no server sample");
            std::thread::sleep(Duration::from_millis(10));
            app.poll_host_metrics();
        }
        let snapshot = app.metrics.snapshot.as_ref().unwrap();
        assert!(snapshot.remote);
        snapshot.metrics.workspace_disk
    };
    assert!(poll(&mut app, &host.root).is_some_and(|d| d.total > 0 && d.used <= d.total));
    assert!(app
        .metrics_tooltip_lines()
        .iter()
        .any(|s| s.contains("robotou-server") && s.contains(env!("CARGO_PKG_VERSION"))));
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
    let row = (0..80)
        .map(|x| terminal.backend().buffer()[(x, 23)].symbol())
        .collect::<String>();
    assert!(
        row.contains("♨") && row.contains("▤") && !row.contains("▤ —"),
        "{row}"
    );
    // A new HostLink starts again at generation one on the same path.
    let (_second_daemon, replacement) = crate::agent_remote::server_for_tests();
    replacement.client().unwrap();
    let old = host
        .link
        .lock()
        .unwrap()
        .replace(replacement.clone())
        .unwrap();
    assert_eq!(old.generation(), replacement.generation());
    assert!(app.poll_host_metrics());
    assert!(app.metrics.snapshot.is_none());
    assert!(poll(&mut app, &host.root).is_some());
    *host.link.lock().unwrap() = None;
    assert!(app.poll_host_metrics());
    assert!(app.metrics.snapshot.is_none());
    *host.link.lock().unwrap() = Some(replacement);
    assert!(poll(&mut app, &host.root.join("missing")).is_none());
}

#[test]
fn remote_status_bar_shows_rtt_quality_degraded_place_menu_and_older_server_fallback() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use robotou_server::HostMetrics;

    use crate::host_metrics::{RttQuality, TelemetrySnapshot};
    use crate::statusbar::StatusItem;

    let (_host, mut app) = test_workspace("status-metrics-remote");

    let draw_buf = |app: &mut App| {
        let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
        terminal.draw(|frame| ui::render(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    };
    let row_of = |buf: &ratatui::buffer::Buffer, y: u16| -> String {
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect()
    };
    let make_snap = |rtt_ms: u64| TelemetrySnapshot {
        metrics: HostMetrics {
            network_addresses: None,
            workspace_disk: None,
            cpu_temp_c: None,
            cpu_percent: Some(33.0),
            cpu_cores: Some(4),
            load_avg: Some([0.5, 0.4, 0.3]),
            mem_used_bytes: Some(2 * 1024 * 1024 * 1024),
            mem_total_bytes: Some(8 * 1024 * 1024 * 1024),
            disk_read_bps: Some(0),
            disk_write_bps: Some(0),
            net_rx_bps: Some(1024),
            net_tx_bps: Some(2048),
            battery_percent: None,
            battery_charging: None,
            hostname: Some("devhost".into()),
            uptime_secs: Some(7200),
        },
        rtt: Some(Duration::from_millis(rtt_ms)),
        remote: true,
        target: "deb@dev".into(),
        collected_at: Instant::now(),
    };

    // Connected remote workspace: shows RTT + quality band (good / fair / poor) and hides absent battery.
    app.set_metrics_snapshot_for_test(make_snap(24));
    assert_eq!(
        app.remote_rtt_quality(Some(Duration::from_millis(24))),
        Some(RttQuality::Good)
    );
    assert_eq!(
        app.remote_rtt_quality(Some(Duration::from_millis(120))),
        Some(RttQuality::Fair)
    );
    assert_eq!(
        app.remote_rtt_quality(Some(Duration::from_millis(320))),
        Some(RttQuality::Poor)
    );
    let buf = draw_buf(&mut app);
    let row2 = row_of(&buf, 29);
    assert!(row2.contains("⇄ deb@dev (devhost)"), "{row2}");
    assert!(
        row2.contains("CPU 33%") && row2.contains("MEM 2.0/8G"),
        "{row2}"
    );
    assert!(row2.contains("● RTT 24ms"), "{row2}");
    assert!(!row2.contains("BAT"), "{row2}");

    // Remote Place tooltip shows remote destination, root, and click hint.
    let place = app
        .status_targets
        .iter()
        .find(|(_, k)| *k == StatusItem::Place)
        .map(|(r, _)| *r)
        .unwrap();
    let place_tip = app.tooltip_at((place.x + 1, place.y)).unwrap().join("\n");
    assert!(
        place_tip.contains("Remote workspace: deb@dev (/home/deb/p)")
            && place_tip.contains("Click opens workspace menu"),
        "{place_tip}"
    );

    // Remote Metrics tooltip includes remote RTT quality.
    let metrics_rect = app
        .status_targets
        .iter()
        .find(|(_, k)| *k == StatusItem::Metrics)
        .map(|(r, _)| *r)
        .unwrap();
    let metrics_tip = app
        .tooltip_at((metrics_rect.x + 1, metrics_rect.y))
        .unwrap()
        .join("\n");
    assert!(
        metrics_tip.contains("Host: deb@dev (devhost)") && metrics_tip.contains("RTT: 24ms (good)"),
        "{metrics_tip}"
    );

    // Clicking remote Place opens upward Workspace menu with remote actions.
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: place.x + 1,
        row: place.y,
        modifiers: KeyModifiers::NONE,
    });
    let Mode::Context(menu) = &app.mode else {
        panic!("remote Place click should open Workspace menu");
    };
    assert!(menu.items.iter().any(|i| i.label == "Switch workspace…"));
    assert!(menu.items.iter().any(|i| i.command.0 == "remote.ports"));
    assert!(menu.items.iter().any(|i| i.command.0 == "remote.terminal"));
    assert!(menu.items.iter().any(|i| i.command.0 == "remote.close"));
    press(&mut app, KeyCode::Esc);

    // Degraded / offline remote connection maps to RttQuality::Degraded and renders offline pill.
    app.remote.connection = None;
    assert_eq!(
        app.remote_rtt_quality(Some(Duration::from_millis(24))),
        Some(RttQuality::Degraded)
    );
    let buf_deg = draw_buf(&mut app);
    let row2_deg = row_of(&buf_deg, 29);
    assert!(row2_deg.contains("● offline"), "{row2_deg}");
    let deg_tip = app.metrics_tooltip_lines().join("\n");
    assert!(deg_tip.contains("RTT: offline (degraded)"), "{deg_tip}");

    // A host-only daemon cannot provide workspace readings. Never substitute local values.
    assert!(
        deg_tip.contains("No readable CPU sensor") && deg_tip.contains("Check workspace access")
    );
    app.metrics.support = crate::host_metrics::MetricsSupport::HostOnly;
    assert!(app
        .metrics_tooltip_lines()
        .join(" ")
        .contains("Update robotou-server"));

    // Without CAN_METRICS the missing readings still give access to the diagnostic card.
    app.set_metrics_unsupported_for_test();
    let buf_old = draw_buf(&mut app);
    let row2_old = row_of(&buf_old, 29);
    assert!(
        !row2_old.contains("CPU") && !row2_old.contains("RTT") && !row2_old.contains("offline"),
        "{row2_old}"
    );
    assert!(
        row2_old.contains("♨ —°C") && row2_old.contains("▤ —%"),
        "{row2_old}"
    );
    assert!(app
        .status_targets
        .iter()
        .any(|(_, k)| *k == StatusItem::Metrics));
    let old_tip = app.metrics_tooltip_lines().join("\n");
    assert!(
        old_tip.contains("Host telemetry unavailable on this server"),
        "{old_tip}"
    );
}

#[test]
fn quark_staged_folder_goes_to_the_open_ssh_workspace_only() {
    let (host, mut app) = test_workspace("quark-workspace");
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("quark-docs");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("remote.txt"), "cloud").unwrap();
    let cache = app.files_root();
    app.import_staged(temp, source, robotou_core::workspace_fs::RelPath::root());
    wait_until(&mut app, "Quark transfer", |app| !app.transfer_running());
    let status = app
        .last_transfer_status()
        .unwrap_or_else(|| panic!("{}", message(&app)));
    assert!(status.counts.copied > 0, "{status:?}");
    assert_eq!(host_text(&host, "quark-docs/remote.txt"), "cloud");
    assert!(!cache.join("quark-docs/remote.txt").exists());
}

#[cfg(target_os = "linux")]
pub(crate) fn quark_workspace() -> App {
    test_workspace("quark-mount-picker").1
}

#[cfg(target_os = "linux")]
pub(crate) fn with_quark_ssh_fixture(test: impl FnOnce(robotou_remote::OpenSsh, &std::path::Path)) {
    with_quark_ssh_outage(|ssh, home, _, _| test(ssh, home));
}

#[cfg(target_os = "linux")]
pub(crate) fn with_quark_ssh_outage(
    test: impl FnOnce(robotou_remote::OpenSsh, &std::path::Path, &dyn Fn(), &dyn Fn()),
) {
    let host = OutageSshd::start();
    test(host.ssh(), &host.home, &|| host.relay.cut(), &|| {
        host.relay.mend()
    });
}

#[test]
fn desktop_paste_uploads_to_host_and_text_checks_destination_on_confirmation() {
    let (host, mut app) = test_workspace("desktop-paste");
    app.execute("panel.toggle_files", vec![]).unwrap();
    wait_until(&mut app, "host tree not ready", |app| {
        crate::tests::screen(app).contains("README.md")
    });
    let source = tempfile::tempdir().unwrap();
    let tree = source.path().join("folder");
    let note = source.path().join("extra note.txt");
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("a"), "inside").unwrap();
    std::fs::write(&note, "note").unwrap();
    let text = note.to_str().unwrap();
    app.handle_paste(text);
    assert!(crate::confirm::asked(&app).contains("deb@dev:"));
    app.answer_confirm(false);
    assert!(!app.transfer_running());
    app.handle_paste(text);
    let original = std::mem::replace(
        &mut app.remote.workspace.as_mut().unwrap().destination,
        "changed".into(),
    );
    app.answer_confirm(true);
    assert!(!app.transfer_running());
    app.remote.workspace.as_mut().unwrap().destination = original;
    app.handle_paste(text);
    app.answer_confirm(true);
    wait_until(&mut app, "text paste did not upload", |app| {
        !app.transfer_running() && host.root.join("extra note.txt").is_file()
    });
    assert_eq!(
        std::fs::read_to_string(host.root.join("extra note.txt")).unwrap(),
        "note"
    );
    crate::file_actions::paste::fixture::FILES.set(vec![tree.clone()]);
    app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
    wait_until(&mut app, "folder did not upload", |app| {
        !app.transfer_running() && host.root.join("folder/a").is_file()
    });
    assert_eq!(
        std::fs::read_to_string(host.root.join("folder/a")).unwrap(),
        "inside"
    );
    assert!(tree.join("a").exists() && note.exists());
}

#[cfg(unix)]
mod remote_layout;

//! The host picker, `/ssh` commands and the connection on the status line, with a fake `ssh`.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use robotou_remote::{ConnectionState, RunOutput, SshError, Transport};

use crate::app::App;
use crate::modes::Mode;
use crate::ui;

const REPORT: &str = "robotou-probe-begin\nos=Linux\narch=x86_64\nhome=/home/deb\nshell=/bin/bash\ntmux=tmux 3.5a\ngit=/usr/bin/git\nrobotou-probe-end\n";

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

fn settle(app: &mut App) {
    let start = Instant::now();
    while app
        .remote
        .connection
        .as_ref()
        .is_some_and(|c| c.state() == &ConnectionState::Connecting)
    {
        assert!(start.elapsed() < Duration::from_secs(10), "no result");
        app.tick();
        std::thread::sleep(Duration::from_millis(1));
    }
    app.tick();
}

fn status_line(app: &mut App) -> String {
    let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
    terminal.draw(|frame| ui::render(frame, app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let y = buffer.area.height - 2;
    (0..buffer.area.width)
        .map(|x| buffer[(x, y)].symbol().to_string())
        .collect()
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

#[test]
fn ssh_connect_shows_the_connection_whatever_has_focus_and_disconnect_clears_it() {
    let (mut app, fake) = app_with(probe_ok());
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('/'));
    for c in "ssh connect deb@dev".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    press(&mut app, KeyCode::Enter);
    settle(&mut app);
    let line = status_line(&mut app);
    assert!(
        line.contains("SSH deb@dev: connected · Linux x86_64 · tmux 3.5a · git"),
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
    app.execute("remote.open", Vec::new()).unwrap();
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
fn ssh_connect_without_a_host_opens_the_picker_and_esc_closes_it() {
    let (mut app, fake) = app_with(probe_ok());
    app.execute("ssh.connect", Vec::new()).unwrap();
    assert!(matches!(app.mode, Mode::HostPicker(_)));
    press(&mut app, KeyCode::Esc);
    assert!(matches!(app.mode, Mode::Normal));
    assert!(fake.destinations.lock().unwrap().is_empty());
}

#[test]
fn with_no_hosts_the_picker_explains_how_to_add_one() {
    let (mut app, _) = app_with(probe_ok());
    app.remote.hosts.clear();
    app.remote.ssh_aliases = Vec::new;
    app.execute("remote.open", Vec::new()).unwrap();
    assert!(matches!(app.mode, Mode::Normal));
    assert!(status_line(&mut app).contains("no remote hosts"));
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
fn ssh_status_reports_the_connection() {
    let (mut app, _) = app_with(probe_ok());
    app.execute("ssh.status", Vec::new()).unwrap();
    assert!(status_line(&mut app).contains("SSH: not connected"));
}

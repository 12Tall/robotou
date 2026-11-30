//! The host picker, `/ssh` commands and the connection on the status line, with a fake `ssh`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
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

/// A host's files kept in a local directory: what `RemoteBackend` gives, without SFTP.
struct DirFiles {
    root: PathBuf,
    fetches: Mutex<Vec<String>>,
}

impl robotou_core::workspace_fs::FileSystemBackend for DirFiles {
    fn list_dir(
        &self,
        dir: &robotou_core::workspace_fs::RelPath,
    ) -> std::io::Result<Vec<robotou_core::workspace_fs::DirEntry>> {
        robotou_core::workspace_fs::LocalBackend::new(&self.root).list_dir(dir)
    }

    fn list_files(&self, cap: usize) -> std::io::Result<Vec<robotou_core::workspace_fs::RelPath>> {
        robotou_core::workspace_fs::LocalBackend::new(&self.root).list_files(cap)
    }
}

impl robotou_remote::RemoteFiles for DirFiles {
    fn fetch(
        &self,
        path: &robotou_core::workspace_fs::RelPath,
        limit: u64,
    ) -> std::io::Result<robotou_remote::Fetched> {
        self.fetches.lock().unwrap().push(path.as_str().to_string());
        let data = std::fs::read(path.to_local(&self.root))?;
        assert!(data.len() as u64 <= limit);
        Ok(robotou_remote::Fetched {
            size: Some(data.len() as u64),
            mtime: Some(7),
            data,
        })
    }
}

/// The "host" every test workspace reads, set once per test binary.
static HOST_FILES: OnceLock<Arc<DirFiles>> = OnceLock::new();

fn host_files() -> Arc<DirFiles> {
    HOST_FILES
        .get_or_init(|| {
            let root =
                std::env::temp_dir().join(format!("robotou-remote-host-{}", std::process::id()));
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
            std::fs::write(root.join("README.md"), "remote readme\n").unwrap();
            Arc::new(DirFiles {
                root,
                fetches: Mutex::new(Vec::new()),
            })
        })
        .clone()
}

fn open_host_files(
    _destination: &str,
    root: &str,
) -> Result<Arc<dyn robotou_remote::RemoteFiles>, String> {
    assert_eq!(root, "/home/deb/p", "the profile's root is opened");
    Ok(host_files())
}

/// An app connected to the profile `dev` with its root open as the workspace, the local
/// project at `local`, and the cache under `cache`.
fn remote_workspace_app(local: &std::path::Path, cache: &std::path::Path) -> App {
    let mut app = App::new_with_root(local);
    let (fake_app, fake) = app_with(probe_ok());
    app.remote.transport = fake;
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

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("robotou-remote-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn remote_open_shows_the_hosts_tree_and_close_brings_back_the_local_one() {
    let local = scratch("local-a");
    std::fs::write(local.join("local.txt"), "").unwrap();
    let cache = scratch("cache-a");
    let mut app = remote_workspace_app(&local, &cache);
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
}

#[test]
fn opening_a_remote_file_fetches_it_and_opens_the_copy_read_only() {
    let local = scratch("local-b");
    let cache = scratch("cache-b");
    let mut app = remote_workspace_app(&local, &cache);
    let copy = app.files_root().join("src").join("main.rs");
    app.open_file(copy.clone());
    wait_until(&mut app, "the file never opened", |app| {
        app.panes
            .values()
            .any(|p| p.open_file_text(&copy).is_some())
    });
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "fn main() {}\n");
    assert!(host_files()
        .fetches
        .lock()
        .unwrap()
        .contains(&"src/main.rs".to_string()));
    let ws = app.remote.workspace.as_ref().unwrap();
    assert_eq!(
        ws.versions[&copy].mtime,
        Some(7),
        "the version is kept for saving"
    );

    // The copy is read-only: typing changes nothing.
    app.execute("editor.insert_text", vec!["oops".into()])
        .unwrap();
    let text = app
        .panes
        .values()
        .find_map(|p| p.open_file_text(&copy))
        .unwrap();
    assert_eq!(text, "fn main() {}\n");
    // And a session does not reopen it as a local file.
    let session = serde_json::to_string(&app.capture()).unwrap();
    assert!(!session.contains("main.rs"), "{session}");
}

#[test]
fn go_to_file_lists_the_remote_project() {
    let local = scratch("local-c");
    std::fs::write(local.join("only-local.txt"), "").unwrap();
    let cache = scratch("cache-c");
    let mut app = remote_workspace_app(&local, &cache);
    app.execute("goto.file", Vec::new()).unwrap();
    wait_until(
        &mut app,
        "the goto list never loaded",
        |app| matches!(&app.mode, Mode::GotoFile(st) if !st.is_loading()),
    );
    let Mode::GotoFile(st) = &app.mode else {
        unreachable!()
    };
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

#[test]
fn the_agent_is_refused_while_the_workspace_is_remote() {
    let local = scratch("local-d");
    std::fs::write(local.join("secret.txt"), "local").unwrap();
    let cache = scratch("cache-d");
    let mut app = remote_workspace_app(&local, &cache);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let id = app.ws.alloc_pane_id();
    app.panes.insert(id, Box::new(Recorder(seen.clone())));
    app.run_agent_tool(
        1,
        "c1".into(),
        "read_file".into(),
        serde_json::json!({"path": "secret.txt"}),
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let (ok, content) = &seen[0];
    assert!(!ok);
    assert!(
        content.contains("remote") && !content.contains("local\n"),
        "{content}"
    );
}

#[test]
fn disconnecting_closes_the_remote_workspace() {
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
    fn render(&mut self, _: ratatui::layout::Rect, _: &mut ratatui::buffer::Buffer, _: bool) {}
    fn handle_event(&mut self, ev: &robotou_core::PaneEvent, _: &mut robotou_core::Ctx) {
        if let robotou_core::PaneEvent::AgentToolResult { ok, content, .. } = ev {
            self.0.lock().unwrap().push((*ok, content.clone()));
        }
    }
}

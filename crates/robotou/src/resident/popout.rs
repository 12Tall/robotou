//! An auxiliary terminal is only a display. The owning App (including its
//! plugins, drafts, PTYs and locks) never leaves the main event loop.
use super::*;
use crate::modes::Mode;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use robotou_core::{session::SessionId, t};
use std::process::Child;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread;
#[cfg(target_os = "linux")]
use std::time::Instant;

pub(crate) const FLAG: &str = "--internal-project-window";

fn endpoint(id: &SessionId) -> String {
    format!("folder-window-{}", id.as_str())
}

pub(crate) fn client(args: &[String]) -> Result<()> {
    let [id] = args else {
        bail!("expected one window id")
    };
    let id = SessionId::try_from(id.clone()).map_err(anyhow::Error::msg)?;
    require_terminal()?;
    display(&mut ipc::connect(&profile()?, &endpoint(&id))?, true)
}

#[cfg(windows)]
fn launch_window(id: &SessionId) -> io::Result<Child> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;
    Command::new(std::env::current_exe()?)
        .creation_flags(CREATE_NEW_CONSOLE)
        .args([FLAG, id.as_str()])
        .spawn()
}

#[cfg(target_os = "linux")]
fn launch_window(id: &SessionId) -> io::Result<Child> {
    if !["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|s| !s.is_empty()))
    {
        return Err(io::ErrorKind::NotConnected.into());
    }
    let exe = std::env::current_exe()?;
    for (program, separator) in [
        ("x-terminal-emulator", "-e"),
        ("gnome-terminal", "--"),
        ("konsole", "-e"),
        ("xterm", "-e"),
    ] {
        let child = Command::new(program)
            .arg(separator)
            .arg(&exe)
            .args([FLAG, id.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match child {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => return result,
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

#[cfg(target_os = "linux")]
fn accept_window(listener: &ipc::Listener, child: &mut Child) -> io::Result<ipc::Stream> {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        match ipc::accept(listener) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            result => return result,
        }
        // Some terminal launchers exit successfully as soon as the desktop accepts the request.
        if Instant::now() >= deadline || child.try_wait()?.is_some_and(|s| !s.success()) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        thread::sleep(Duration::from_millis(25));
    }
}

struct Turn {
    caps: crate::preview::inline::graphics::Display,
    event: Option<Event>,
    response: SyncSender<Frame>,
}

fn serve(tx: SyncSender<Turn>, dir: PathBuf) -> io::Result<()> {
    let id = SessionId::generate();
    let listener = ipc::listen(&dir, &endpoint(&id))?;
    let mut child = launch_window(&id)?;
    #[cfg(windows)]
    let stream = ipc::accept_child(&listener, &mut child);
    #[cfg(target_os = "linux")]
    let stream = accept_window(&listener, &mut child);
    drop(listener);
    thread::spawn(move || {
        let _ = child.wait();
    });
    let mut stream = stream?;
    ipc::configure(&stream)?;
    ipc::send(&mut stream, &Reply::Ready)?;
    loop {
        let (caps, event) = ipc::recv::<images::Input>(&mut stream)?.split();
        let (response, rx) = mpsc::sync_channel(1);
        let frame = if tx
            .send(Turn {
                caps,
                event,
                response,
            })
            .is_ok()
        {
            rx.recv_timeout(Duration::from_secs(15))
                .unwrap_or(Frame::Closed)
        } else {
            Frame::Closed
        };
        ipc::send(&mut stream, &frame)?;
        if matches!(frame, Frame::Closed) {
            return Ok(());
        }
    }
}

pub(crate) struct Window {
    turns: Receiver<Turn>,
    images: images::Outgoing,
    display: Option<Display>,
    dirty: bool,
}

impl App {
    pub(crate) fn toggle_project_window(&mut self) -> Result<()> {
        if self.desk.secondary {
            self.desk.recall = true;
        } else if self.desk.window.is_some() {
            self.close_project_window();
        } else {
            if !self.desk.attached() || self.modal.is_some() || !matches!(self.mode, Mode::Normal) {
                bail!(t!("Close the dialog before moving this project"));
            }
            let dir = profile()?;
            let (tx, turns) = mpsc::sync_channel(1);
            thread::Builder::new()
                .name("project-display".into())
                .spawn(move || {
                    let _ = serve(tx, dir);
                })?;
            self.desk.window = Some(Window {
                images: Default::default(),
                turns,
                display: None,
                dirty: true,
            });
            self.notify(t!("Opening project window…"));
        }
        Ok(())
    }

    pub(crate) fn close_project_window(&mut self) {
        self.desk.window = None;
        self.desk.recall = false;
        if std::mem::take(&mut self.desk.secondary) {
            if matches!(
                self.mode,
                Mode::Password(_) | Mode::Confirm(_) | Mode::TransferConfirm(_)
            ) {
                self.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            }
            self.quit_armed = false;
            self.workspace_switch_armed = false;
            self.set_application_focused(!self.desk.parked);
        }
    }

    // Taking the window makes render() use the real layout only during this turn.
    pub(crate) fn poll_window(&mut self, changed: bool, can_return: bool) -> bool {
        let Some(mut window) = self.desk.window.take() else {
            return false;
        };
        window.dirty |= changed;
        let was_open = self.desk.secondary;
        match window.turns.try_recv() {
            Err(TryRecvError::Empty) => {
                self.desk.window = Some(window);
                return false;
            }
            Ok(turn) => {
                if window.process(self, turn, can_return).is_ok() {
                    self.desk.window = Some(window);
                    return !was_open;
                }
            }
            Err(TryRecvError::Disconnected) => {}
        }
        if !was_open {
            self.alert(t!(
                "Could not open a project window. Check the desktop and terminal, then retry."
            ));
        }
        self.close_project_window();
        true
    }
}

impl Window {
    fn process(&mut self, app: &mut App, turn: Turn, can_return: bool) -> Result<()> {
        if !app.desk.secondary {
            if !matches!(turn.event, Some(Event::Resize(..)))
                || !matches!(app.mode, Mode::Normal)
                || app.modal.is_some()
                || app.switch_to.is_some()
                || app.desk.request.is_some()
                || !app.allow_leave_focused()
            {
                bail!("workspace unavailable");
            }
            app.desk.secondary = true;
            app.set_application_focused(true);
        }
        if let Some(Event::Resize(w, h)) = turn.event {
            self.display = Some(Display::new(viewport(w, h)?)?);
        }
        self.dirty |= app.image_display != turn.caps;
        app.image_display = turn.caps;
        self.dirty |= run::apply_input(app, turn.event);
        if app.desk.recall && !can_return {
            app.desk.recall = false;
            app.notify(t!(
                "Main window busy. Finish the current action there and try again."
            ));
            self.dirty = true;
        }
        // A parked view must survive a failed leave/save in the main window.
        // Desk::activate drops its receiver only once the switch succeeds.
        if app.desk.recall && !app.desk.parked {
            let _ = turn.response.send(Frame::Closed);
            bail!("returned");
        }
        let text = if std::mem::take(&mut self.dirty) {
            self.display
                .as_mut()
                .context("missing viewport")?
                .paint(app)?
        } else {
            String::new()
        };
        // The desk transfers the shared OTP pane just after this frame.
        self.dirty = app.desk.request_otp;
        turn.response
            .send(
                self.images
                    .frame(text, app.image_paint(app.screen.width, app.screen.height))?,
            )
            .map_err(|_| anyhow::anyhow!("display closed"))
    }
}

pub(crate) fn primary_input(app: &mut App, event: Option<Event>) -> bool {
    match event {
        Some(Event::Key(key)) if key.kind != KeyEventKind::Release => {
            if matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
                app.close_project_window();
                return true;
            }
            if app.keymap.lookup(&key, None).is_some_and(|b| {
                matches!(
                    b.command.as_str(),
                    "workspace.pick" | "menu.bar" | "session.prev" | "session.next"
                )
            }) {
                app.close_project_window();
                app.handle_key(key);
                return true;
            }
        }
        Some(Event::Mouse(mouse)) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
            app.close_project_window();
            return true;
        }
        _ => {}
    }
    false
}

pub(crate) fn placeholder(frame: &mut ratatui::Frame, app: &App) {
    use ratatui::widgets::{Paragraph, Wrap};
    let message = t!("Project in a separate window. Press Enter or click to bring it back.");
    let mut lines = vec![message, String::new()];
    lines.extend(
        app.desk
            .tabs
            .iter()
            .map(|tab| format!("{}  {}", tab.label, tab.place)),
    );
    frame.render_widget(
        Paragraph::new(lines.join("\n"))
            .centered()
            .wrap(Wrap { trim: true }),
        frame.area(),
    );
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{app::Launcher, tests::screen};
    fn attach(app: &mut App) -> SyncSender<Turn> {
        let (tx, turns) = mpsc::sync_channel(1);
        app.desk.window = Some(Window {
            images: Default::default(),
            turns,
            display: None,
            dirty: true,
        });
        tx
    }

    fn turn(tx: &SyncSender<Turn>, app: &mut App, desk: &mut Desk, event: Event) -> Frame {
        let (response, rx) = mpsc::sync_channel(1);
        tx.try_send(Turn {
            caps: Default::default(),
            event: Some(event),
            response,
        })
        .unwrap();
        run::advance(app, desk, None);
        rx.try_recv()
            .unwrap_or_else(|err| panic!("{err:?} {}", screen(app)))
    }

    #[test]
    fn single_project_ignores_other_input_and_recovers_after_disconnect_or_cancel() {
        let mut app = App::new_default();
        let mut desk = Desk::default();
        desk.sync(&mut app);
        let tx = attach(&mut app);
        app.toggle_project_window().unwrap();
        assert!(tx
            .send(Turn {
                caps: Default::default(),
                event: None,
                response: mpsc::sync_channel(1).0
            })
            .is_err());
        let tx = attach(&mut app);
        drop(tx);
        assert!(desk.poll_windows(&mut app, false));
        assert!(!app.desk.away());
        let tx = attach(&mut app);
        assert!(
            matches!(turn(&tx,&mut app,&mut desk,Event::Resize(96,28)),Frame::Paint(s) if !s.is_empty())
        );
        assert!(screen(&mut app).contains("separate window"));
        let window = app.desk.window.take();
        for command in [
            "workspace.open_prompt",
            "workspace.open_local_prompt",
            "remote.open",
            "session.new_prompt",
            "session.activity",
            "workspace.prune",
        ] {
            assert!(app.execute(command, vec![]).is_err(), "{command}");
            assert!(matches!(app.mode, Mode::Normal));
        }
        app.open_menu(0);
        assert!(
            matches!(&app.mode, Mode::Context(m) if m.items.iter().all(|item| !crate::desk::main_window_only(item.command.as_str())))
        );
        app.open_menu(6);
        let Mode::Context(sessions) = &app.mode else {
            panic!("no Sessions menu")
        };
        assert_eq!(sessions.items.len(), 2);
        assert_eq!(sessions.items[0].command.as_str(), "session.popout");
        assert_eq!(sessions.items[1].command.as_str(), "sessions.open");
        app.mode = Mode::Normal;
        app.desk.window = window;
        run::advance(&mut app, &mut desk, Some(Event::Paste("stale".into())));
        assert!(app.unsaved_files().is_empty());
        drop(tx);
        run::advance(&mut app, &mut desk, None);
        assert!(!app.desk.away());
        assert!(!app.quit);
        assert!(!screen(&mut app).contains("separate window"));
    }

    #[test]
    fn window_handoff_keeps_unsaved_edits_and_plugins_in_their_project() {
        const CHILD: &str = "ROBOTOU_TEST_PROJECT_WINDOW";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir().unwrap();
            assert!(Command::new(std::env::current_exe().unwrap())
                .args(["--exact","resident::popout::tests::window_handoff_keeps_unsaved_edits_and_plugins_in_their_project"])
                .env(CHILD,"1").env(robotou_core::config::HOME_ENV,home.path())
                .status().unwrap().success());
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("draft.txt");
        std::fs::write(&path, "original").unwrap();
        let mut app = App::new_with_root(root.path());
        app.execute("session.save", vec!["alpha".into()]).unwrap();
        let mut desk = Desk::default();
        desk.sync(&mut app);
        let alpha = app.desk.id;
        app.execute("session.new", vec!["beta".into()]).unwrap();
        assert!(desk.poll(&mut app));
        let beta = app.desk.id;
        let plugins = tempfile::tempdir().unwrap();
        app.load_plugins(crate::plugin_tests::fake_plugins(
            plugins.path(),
            "greet",
            "",
        ));
        app.execute("plugins.enable", vec!["greet".into()]).unwrap();
        app.answer_confirm(true);
        app.execute("plugin.greet.hello", vec![]).unwrap();
        crate::plugin_tests::wait_status(&mut app, "greet: hello Ada");
        if matches!(app.mode, Mode::Confirm(_)) {
            assert!(crate::confirm::asked(&app).contains("LSP"));
            app.answer_confirm(false);
        }
        app.open_modal(Launcher::Otp);
        app.close_modal();
        app.open_file(path.clone());
        if matches!(app.mode, Mode::Confirm(_)) {
            assert!(crate::confirm::asked(&app).contains("LSP"));
            app.answer_confirm(false);
        }
        app.handle_paste("before-");
        assert!(matches!(app.mode, Mode::Normal), "{}", screen(&mut app));
        let tx = attach(&mut app);
        assert!(matches!(
            turn(&tx, &mut app, &mut desk, Event::Resize(100, 30)),
            Frame::Paint(_)
        ));
        assert_eq!(app.desk.id, alpha);
        assert!(app.boxes.contains_key(&Launcher::Otp));
        assert!(app.plugins_running().is_empty());
        assert!(screen(&mut app).contains("↗ beta*"));
        // The same OTP box follows its launcher, with at most one owner.
        let click = |(x, y)| {
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            })
        };
        let otp = app
            .hitmap
            .entries
            .iter()
            .find_map(|(rect, hit)| {
                matches!(hit,robotou_core::Hit::AddonLauncher { addon, .. } if addon=="otp")
                    .then_some((rect.x + 1, rect.y))
            })
            .unwrap();
        turn(&tx, &mut app, &mut desk, click(otp));
        assert!(!app.boxes.contains_key(&Launcher::Otp));
        app.open_modal(Launcher::Otp);
        assert!(app.modal.is_none());
        turn(
            &tx,
            &mut app,
            &mut desk,
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        );
        assert!(app.boxes.contains_key(&Launcher::Otp));
        turn(&tx, &mut app, &mut desk, Event::Paste("during-".into()));
        assert!(app.unsaved_files().is_empty());
        // A copy in the secondary terminal must also be available in the primary.
        for (key, mods) in [
            (KeyCode::Char('1'), KeyModifiers::ALT),
            (KeyCode::Down, KeyModifiers::NONE),
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
            (KeyCode::Char('1'), KeyModifiers::ALT),
        ] {
            turn(
                &tx,
                &mut app,
                &mut desk,
                Event::Key(KeyEvent::new(key, mods)),
            );
        }
        assert!(app.can_paste_files());
        let alt_q = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
        app.open_menu(0);
        assert!(matches!(
            turn(&tx, &mut app, &mut desk, alt_q.clone()),
            Frame::Paint(_)
        ));
        assert_eq!(app.desk.id, alpha);
        assert!(matches!(app.mode, Mode::Context(_)));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        run::advance(&mut app, &mut desk, None);
        assert_eq!(app.desk.id, alpha, "never replay a rejected switch");
        turn(&tx, &mut app, &mut desk, alt_q);
        assert!(tx
            .try_send(Turn {
                caps: Default::default(),
                event: None,
                response: mpsc::sync_channel(1).0
            })
            .is_err());
        assert_eq!(app.desk.id, beta);
        assert!(app
            .notices
            .history()
            .any(|notice| notice.text.contains("Main window busy")));
        assert!(app.can_paste_files());
        assert!(!app.quit);
        assert!(app.boxes.contains_key(&Launcher::Otp));
        assert_eq!(app.plugins_running(), ["greet"]);
        assert!(screen(&mut app).contains("before-during-original"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
        app.plugins.stop_all();
    }
}

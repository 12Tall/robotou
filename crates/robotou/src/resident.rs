//! A workspace owner with a replaceable display. The owner has no controlling
//! terminal. Only the foreground client changes terminal modes or reads terminal input.
//! One connection, one synchronous event/frame exchange: no input queue to replay on
//! reconnect, no secret-bearing screen history or draft files in the transport.
use std::io::{self, IsTerminal, Write};
#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use crossterm::{
    event::Event,
    queue,
    terminal::{self, Clear, ClearType, SetTitle},
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::{Terminal, TerminalOptions, Viewport};
use serde::{Deserialize, Serialize};

use crate::app::App;
use crate::desk::Desk;
use crate::run::{self, Step};
use crate::{live_ipc as ipc, term_setup, ui, Parsed};

mod images;
pub(crate) mod popout;

// The reserved folder prefix keeps this endpoint disjoint from named editing peers.
const ENDPOINT: &str = "folder-resident-display-v1";
pub(crate) const WORKER: &str = "--internal-resident-owner";

/// The display belongs to the desk, not to a terminal tab or to OS window focus.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attachment {
    #[default]
    Direct,
    Connected,
    Detaching,
    Detached,
}

#[derive(Serialize, Deserialize)]
enum Hello {
    Attach,
    Status,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Ready,
    Status {
        attached: bool,
        sessions: usize,
        pid: u32,
        #[serde(default)]
        pixels: bool,
    },
    Refused(String),
}

#[derive(Serialize, Deserialize)]
enum Frame {
    Paint(String),
    Image(images::Part),
    Detached,
    Closed,
}

fn profile() -> Result<PathBuf> {
    robotou_core::config::data_dir().context("profile unavailable")
}

fn require_terminal() -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("a resident display requires an interactive terminal");
    }
    #[cfg(windows)]
    if !crossterm::ansi_support::supports_ansi() {
        bail!("a resident display requires an ANSI terminal");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn launch(args: &[String]) -> Result<()> {
    require_terminal()?;
    // A private first connection avoids racing another launcher for the first frame.
    let (mut client, child_socket) = ipc::Stream::pair()?;
    ipc::configure(&client)?;
    let mut child = Command::new(std::env::current_exe()?)
        .arg(WORKER)
        .args(args)
        .stdin(Stdio::from(OwnedFd::from(child_socket)))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let result = display(&mut client, true);
    // A detached owner must outlive this client. Never kill it on transport loss.
    let _ = child.try_wait();
    result
}

#[cfg(windows)]
fn owner_command() -> io::Result<Command> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};
    let mut command = Command::new(std::env::current_exe()?);
    command
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        // Encode ANSI into memory instead of calling console APIs in the owner.
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

#[cfg(windows)]
pub(crate) fn launch(args: &[String]) -> Result<()> {
    require_terminal()?;
    let dir = profile()?;
    std::fs::create_dir_all(&dir)?;
    // Bind before spawn. The temporary name is not a credential: the ACL and
    // the connecting child PID are both checked before any display input.
    let id = robotou_core::session::SessionId::generate();
    let listener = ipc::listen(&dir, id.as_str())?;
    let mut child = owner_command()?
        .arg(WORKER)
        .arg(id.as_str())
        .args(args)
        .spawn()?;
    let mut client = ipc::accept_child(&listener, &mut child)?;
    drop(listener);
    display(&mut client, true)
}

pub(crate) fn worker(args: &[String]) -> Result<()> {
    #[cfg(windows)]
    let (bootstrap_name, args) = args.split_first().context("missing display endpoint")?;
    let Parsed::Resident(opts) =
        crate::parse_args(args.iter().cloned()).map_err(anyhow::Error::msg)?
    else {
        bail!("invalid resident invocation");
    };
    let dir = profile()?;
    #[cfg(target_os = "linux")]
    let mut bootstrap = {
        // Take the bootstrap socket away from stdin before starting any subprocesses.
        let stream = ipc::Stream::from(io::stdin().as_fd().try_clone_to_owned()?);
        ipc::validate_peer(&stream)?;
        rustix::stdio::dup2_stdin(std::fs::File::open("/dev/null")?)?;
        rustix::process::setsid()?;
        ipc::configure(&stream)?;
        std::fs::create_dir_all(&dir)?;
        stream
    };
    #[cfg(windows)]
    let mut bootstrap = ipc::connect(&dir, bootstrap_name)?;
    let socket = match ipc::listen(&dir, ENDPOINT) {
        Ok(socket) => socket,
        Err(error) => {
            let reason = if error.kind() == io::ErrorKind::AddrInUse {
                "resident owner already running; use robotou --resume".to_owned()
            } else {
                error.to_string()
            };
            ipc::send(&mut bootstrap, &Reply::Refused(reason))?;
            return Err(error.into());
        }
    };
    let mut owner = Owner {
        socket,
        initial: Some(bootstrap),
    };
    let result = crate::start(opts, Some(&mut owner));
    if let (Err(error), Some(mut initial)) = (&result, owner.initial.take()) {
        let _ = ipc::send(&mut initial, &Reply::Refused(format!("{error:#}")));
    }
    result
}

pub(crate) fn connect(attach: bool) -> Result<()> {
    if attach {
        require_terminal()?;
    }
    let mut stream =
        ipc::connect(&profile()?, ENDPOINT).context("no resident workspace for this profile")?;
    ipc::send(&mut stream, &Hello::Status)?;
    let Reply::Status {
        attached,
        sessions,
        pid,
        pixels,
    } = ipc::recv(&mut stream)?
    else {
        bail!("invalid resident status");
    };
    if attach {
        drop(stream);
        let mut stream = ipc::connect(&profile()?, ENDPOINT)?;
        ipc::send(&mut stream, &Hello::Attach)?;
        return display(&mut stream, pixels);
    }
    println!(
        "robotou: {} · {sessions} session(s) · pid {pid}",
        if attached { "attached" } else { "detached" }
    );
    Ok(())
}

fn display(stream: &mut ipc::Stream, pixels: bool) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    match ipc::recv(stream)? {
        Reply::Ready => {}
        Reply::Refused(message) => bail!(message),
        Reply::Status { .. } => bail!("unexpected resident handshake"),
    }
    term_setup::install_panic_hook();
    let detached = {
        let (_terminal, _guard) = term_setup::enter()?;
        let (w, h) = terminal::size()?;
        // The first response is always a full paint. Do not read any user input first.
        let mut event = Some(Event::Resize(w, h));
        let mut incoming = images::Incoming::default();
        let mut caps = crate::preview::inline::graphics::Display::default();
        loop {
            if pixels {
                if matches!(event, Some(Event::Resize(..) | Event::FocusGained)) {
                    caps = crate::preview::inline::graphics::Display::detect();
                }
                ipc::send(stream, &images::Input::Pixels { caps, event })?;
            } else {
                ipc::send(stream, &event)?;
            }
            let mut more = false;
            match ipc::recv(stream).context(
                "display disconnected; check robotou --resident-status before reconnecting",
            )? {
                Frame::Paint(text) => incoming.text(&mut io::stdout().lock(), &text)?,
                Frame::Image(part) => {
                    more = incoming.image(&mut io::stdout().lock(), part, caps)?
                }
                Frame::Closed => break false,
                Frame::Detached => break true,
            }
            event = if more {
                crossterm::event::poll(Duration::ZERO)?
                    .then(crossterm::event::read)
                    .transpose()?
            } else {
                run::input()?
            };
        }
    };
    if detached {
        println!(
            "{}",
            robotou_core::t!("robotou detached; reconnect with robotou --resume")
        );
    }
    Ok(())
}

pub(crate) struct Owner {
    socket: ipc::Listener,
    initial: Option<ipc::Stream>,
}

impl Owner {
    /// An attached display cannot be displaced by another launcher, even under
    /// the same account. Status never includes names, paths, frames or buffer text.
    fn accept(&self, app: &App, attached: bool) -> io::Result<Option<ipc::Stream>> {
        let mut stream = ipc::accept(&self.socket)?;
        stream.set_read_timeout(Some(Duration::from_millis(250)))?;
        let reply = match ipc::recv(&mut stream)? {
            Hello::Status => Reply::Status {
                attached,
                sessions: app.desk.tabs.len(),
                pid: std::process::id(),
                pixels: true,
            },
            Hello::Attach if attached => {
                Reply::Refused("resident workspace already has a display".into())
            }
            Hello::Attach => {
                ipc::configure(&stream)?;
                return Ok(Some(stream));
            }
        };
        ipc::send(&mut stream, &reply)?;
        Ok(None)
    }

    pub fn serve(&mut self, app: &mut App, desk: &mut Desk) -> Result<()> {
        desk.sync(app);
        let mut next = self.initial.take();
        loop {
            if let Some(mut stream) = next.take() {
                app.desk.display = Attachment::Connected;
                app.set_application_focused(true);
                let outcome = self.attached(&mut stream, app, desk);
                if matches!(outcome, Ok(End::Closed)) {
                    let _ = ipc::send(&mut stream, &Frame::Closed);
                    return Ok(());
                }
                desk.disconnect_display(app);
                if matches!(outcome, Ok(End::Detached)) {
                    let _ = ipc::send(&mut stream, &Frame::Detached);
                }
            }
            if matches!(run::advance(app, desk, None), Step::Exit) {
                return Ok(());
            }
            next = self.accept(app, false).ok().flatten();
            if next.is_none() {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    fn attached(&self, stream: &mut ipc::Stream, app: &mut App, desk: &mut Desk) -> Result<End> {
        ipc::send(stream, &Reply::Ready)?;
        let mut screen = None;
        let mut area = Rect::default();
        let mut outgoing = images::Outgoing::default();
        loop {
            let (caps, input) = ipc::recv::<images::Input>(stream)?.split();
            let remeasure = app.image_display != caps;
            app.image_display = caps;
            if let Some(Event::Resize(w, h)) = input {
                area = viewport(w, h)?;
                screen = None;
            } else if screen.is_none() {
                bail!("missing initial display size");
            }
            let changed = match run::advance(app, desk, input) {
                Step::Exit => return Ok(End::Closed),
                Step::Switch => {
                    screen = None;
                    true
                }
                Step::Tick(changed) => changed,
            };
            if app.desk.display == Attachment::Detaching {
                return Ok(End::Detached);
            }
            let _ = self.accept(app, true);
            app.image_display = caps;
            let text = if remeasure || changed || screen.is_none() {
                let display = match &mut screen {
                    Some(display) => display,
                    None => screen.insert(Display::new(area)?),
                };
                display.paint(app)?
            } else {
                String::new()
            };
            let frame = outgoing.frame(text, app.image_paint(area.width, area.height))?;
            ipc::send(stream, &frame)?;
        }
    }
}

enum End {
    Closed,
    Detached,
}

fn viewport(w: u16, h: u16) -> Result<Rect> {
    if w == 0 || h == 0 || w > 1000 || h > 500 || u32::from(w) * u32::from(h) > 160_000 {
        bail!("unsupported resident display size");
    }
    Ok(Rect::new(0, 0, w, h))
}

/// A new fixed viewport on every attach, resize and slot switch avoids querying
/// a nonexistent owner TTY or reusing a diff from the previous terminal.
struct Display {
    terminal: Terminal<CrosstermBackend<Vec<u8>>>,
    title: String,
}

impl Display {
    fn new(area: Rect) -> io::Result<Self> {
        let mut backend = CrosstermBackend::new(Vec::new());
        queue!(backend, Clear(ClearType::All))?;
        let terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(area),
            },
        )?;
        Ok(Self {
            terminal,
            title: String::new(),
        })
    }

    fn paint(&mut self, app: &mut App) -> Result<String> {
        let title = crate::workspace_title(&app.workspace_place());
        if self.title != title {
            queue!(
                self.terminal.backend_mut(),
                SetTitle(format!("🥕 robotou — {title}"))
            )?;
            self.title = title;
        }
        self.terminal.draw(|frame| ui::render(frame, app))?;
        Ok(String::from_utf8(std::mem::take(
            self.terminal.backend_mut().writer_mut(),
        ))?)
    }
}

#[cfg(all(test, windows))]
mod windows_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_limits_and_fresh_paint_after_resize() {
        #[cfg(windows)]
        if !crossterm::ansi_support::supports_ansi() {
            // Like the real owner, a test runner with redirected output needs TERM.
            assert!(owner_command()
                .unwrap()
                .args([
                    "--exact",
                    "resident::tests::display_limits_and_fresh_paint_after_resize"
                ])
                .status()
                .unwrap()
                .success());
            return;
        }
        assert!(viewport(0, 10).is_err());
        assert!(viewport(u16::MAX, u16::MAX).is_err());
        assert!(viewport(900, 400).is_err());
        let mut app = App::new_default();
        for (width, height) in [(100, 30), (48, 10), (120, 42)] {
            let area = viewport(width, height).unwrap();
            let mut display = Display::new(area).unwrap();
            let paint = display.paint(&mut app).unwrap();
            assert_eq!(app.screen, area);
            assert!(paint.contains("\x1b[2J"));
            assert!(paint.contains("robotou"));
        }
    }

    #[test]
    fn only_direct_detach_parks_the_display_not_a_confirmed_terminal_close() {
        let mut app = App::new_default();
        app.desk.display = Attachment::Connected;
        app.execute("app.detach", vec![]).unwrap();
        assert_eq!(app.desk.display, Attachment::Detaching);
        assert!(!app.quit);
        assert!(!app.detached);

        let mut closing = App::new_default();
        closing.desk.display = Attachment::Connected;
        closing
            .execute("app.detach", vec![robotou_core::CONFIRMED.into()])
            .unwrap();
        assert!(closing.quit);
        assert_ne!(closing.desk.display, Attachment::Detaching);
    }
}

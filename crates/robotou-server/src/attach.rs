//! `robotou server attach`: shows one session in this terminal, as `tmux attach` does. robotou
//! runs it in a PTY of its own (or through `ssh -t`); killing it detaches, and the session runs
//! on in the server.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ratatui::crossterm::terminal;

use crate::client::{AttachOptions, Attached, Client, Incoming};
use crate::place::Place;

/// How the attach ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// The session's program ended with this code.
    Exited(u32),
    /// This terminal closed its input, or the server went away; the session may run on.
    Detached,
}

/// Shows the session `name` (made in `cwd` with `shell` when missing) of the server at `place`,
/// starting the server from `exe` when needed, until it ends or this terminal goes.
pub fn attach(place: &Place, exe: &Path, name: &str, cwd: &str, shell: &str) -> io::Result<Ending> {
    relay(place, exe, name, cwd, shell, AttachOptions::default())
}

/// As [`attach`], opting a robotou-owned local relay into integration when supported.
#[allow(clippy::too_many_arguments)]
pub fn attach_with_options(
    place: &Place,
    exe: &Path,
    name: &str,
    cwd: &str,
    shell: &str,
    integration: bool,
    history_exclude: Vec<String>,
    attachment: Option<u64>,
    agent_checkpoint: bool,
) -> io::Result<Ending> {
    relay(
        place,
        exe,
        name,
        cwd,
        shell,
        AttachOptions {
            integration,
            history_exclude,
            attachment,
            agent_checkpoint,
            ..Default::default()
        },
    )
}

pub(crate) fn relay(
    place: &Place,
    exe: &Path,
    name: &str,
    cwd: &str,
    shell: &str,
    mut options: AttachOptions,
) -> io::Result<Ending> {
    options.environment = options.integration.then(crate::proto::Environment::here);
    let (cols, rows) = terminal::size().unwrap_or((80, 24));
    let initial = (cols.max(10), rows.max(2));
    let attached = Client::connect_or_start(place, exe)?
        .attach_with_options(name, cwd, shell, initial.1, initial.0, options)?;
    let size = terminal::size()
        .map(|(cols, rows)| (cols.max(10), rows.max(2)))
        .unwrap_or(initial);
    if size != initial {
        attached.resize(size.1, size.0)?;
    }
    let _raw = RawMode::enter();
    let done = Arc::new(AtomicBool::new(false));
    {
        let attached = attached.clone();
        let done = Arc::clone(&done);
        std::thread::spawn(move || copy_input(&attached, &done));
    }
    {
        let attached = attached.clone();
        let done = Arc::clone(&done);
        std::thread::spawn(move || follow_size(&attached, &done, size));
    }
    let mut out = console::Output::new();
    let ending = loop {
        if done.load(Ordering::Relaxed) {
            break Ending::Detached;
        }
        match attached.next() {
            Ok(Some(Incoming::Output(bytes))) => {
                if out.write_all(&bytes).and_then(|()| out.flush()).is_err() {
                    break Ending::Detached;
                }
            }
            Ok(Some(Incoming::Exited(code))) => break Ending::Exited(code),
            Ok(Some(Incoming::Detached) | None) | Err(_) => break Ending::Detached,
        }
    };
    done.store(true, Ordering::Relaxed);
    Ok(ending)
}

/// Keys typed here go to the session, until this terminal's input ends.
fn copy_input(attached: &Attached, done: &AtomicBool) {
    let mut input = console::Input::new();
    let mut buf = [0u8; 4096];
    while !done.load(Ordering::Relaxed) {
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if attached.input(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    // The main thread stops at the session's next output; robotou ends a detach by killing
    // this process anyway.
    done.store(true, Ordering::Relaxed);
}

/// Passes size changes on. Polling works the same on every system (no SIGWINCH on Windows).
fn follow_size(attached: &Attached, done: &AtomicBool, mut last: (u16, u16)) {
    while !done.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(30));
        if let Ok((cols, rows)) = terminal::size() {
            let size = (cols.max(10), rows.max(2));
            if size != last {
                last = size;
                if attached.resize(size.1, size.0).is_err() {
                    break;
                }
            }
        }
    }
}

/// Raw mode for the time of the attach: keys reach the session as typed.
struct RawMode {
    on: bool,
    #[cfg(windows)]
    modes: Option<console::Modes>,
}

impl RawMode {
    fn enter() -> RawMode {
        let on = terminal::enable_raw_mode().is_ok();
        RawMode {
            on,
            #[cfg(windows)]
            modes: console::enable_vt(),
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(modes) = self.modes.take() {
            console::restore(modes);
        }
        if self.on {
            let _ = terminal::disable_raw_mode();
        }
    }
}

#[cfg(not(windows))]
mod console {
    use std::io::{self, Read, Write};

    /// Standard output as bytes.
    pub struct Output(io::Stdout);

    impl Output {
        pub fn new() -> Output {
            Output(io::stdout())
        }
    }

    impl Write for Output {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.0.lock().flush()
        }
    }

    /// Standard input as bytes.
    pub struct Input(io::Stdin);

    impl Input {
        pub fn new() -> Input {
            Input(io::stdin())
        }
    }

    impl Read for Input {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.lock().read(buf)
        }
    }
}

/// The Windows console read and written as bytes (UTF-8 and VT sequences), not through the
/// standard library's UTF-16 console layer, which refuses bytes that are not whole UTF-8.
#[cfg(windows)]
mod console {
    use std::io::{self, Read, Write};

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
    use windows_sys::Win32::System::Console::{
        GetConsoleCP, GetConsoleMode, GetConsoleOutputCP, GetStdHandle, SetConsoleCP,
        SetConsoleMode, SetConsoleOutputCP, DISABLE_NEWLINE_AUTO_RETURN,
        ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE,
    };

    const UTF8: u32 = 65001;

    fn handle(which: u32) -> HANDLE {
        // SAFETY: GetStdHandle has no preconditions.
        unsafe { GetStdHandle(which) }
    }

    /// The console's modes and code pages before the attach.
    pub struct Modes {
        input: u32,
        output: u32,
        input_cp: u32,
        output_cp: u32,
    }

    /// VT sequences both ways and UTF-8 code pages.
    pub fn enable_vt() -> Option<Modes> {
        let (input, output) = (handle(STD_INPUT_HANDLE), handle(STD_OUTPUT_HANDLE));
        let (mut in_mode, mut out_mode) = (0u32, 0u32);
        // SAFETY: the handles are the process's own; the out-pointers are valid u32s.
        unsafe {
            if GetConsoleMode(input, &mut in_mode) == 0
                || GetConsoleMode(output, &mut out_mode) == 0
            {
                return None;
            }
            let modes = Modes {
                input: in_mode,
                output: out_mode,
                input_cp: GetConsoleCP(),
                output_cp: GetConsoleOutputCP(),
            };
            SetConsoleMode(input, in_mode | ENABLE_VIRTUAL_TERMINAL_INPUT);
            SetConsoleMode(
                output,
                out_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN,
            );
            SetConsoleCP(UTF8);
            SetConsoleOutputCP(UTF8);
            Some(modes)
        }
    }

    pub fn restore(modes: Modes) {
        // SAFETY: as in enable_vt.
        unsafe {
            SetConsoleMode(handle(STD_INPUT_HANDLE), modes.input);
            SetConsoleMode(handle(STD_OUTPUT_HANDLE), modes.output);
            SetConsoleCP(modes.input_cp);
            SetConsoleOutputCP(modes.output_cp);
        }
    }

    pub struct Output(HANDLE);

    impl Output {
        pub fn new() -> Output {
            Output(handle(STD_OUTPUT_HANDLE))
        }
    }

    impl Write for Output {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut written = 0u32;
            let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            // SAFETY: buf is valid for len bytes; written is a valid out-pointer.
            let ok = unsafe {
                WriteFile(
                    self.0,
                    buf.as_ptr(),
                    len,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(written as usize)
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub struct Input(HANDLE);

    impl Input {
        pub fn new() -> Input {
            Input(handle(STD_INPUT_HANDLE))
        }
    }

    impl Read for Input {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut read = 0u32;
            let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            // SAFETY: buf is valid for len bytes; read is a valid out-pointer.
            let ok = unsafe {
                ReadFile(
                    self.0,
                    buf.as_mut_ptr(),
                    len,
                    &mut read,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(read as usize)
            }
        }
    }

    // The handles are the process's standard handles, usable from any thread.
    unsafe impl Send for Output {}
    unsafe impl Send for Input {}
}

//! Shared terminal controls for the REPL and std.tui.

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Size {
    pub rows: usize,
    pub cols: usize,
}
use std::io::{self, StdinLock, StdoutLock};

// The layouts and constants below are for the Linux x86-64 libc ABI.
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
mod linux {
    use super::*;
    use std::ffi::{c_int, c_ulong};
    use std::io::IsTerminal;
    use std::os::fd::{AsRawFd, RawFd};

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Termios {
        iflag: u32,
        oflag: u32,
        cflag: u32,
        lflag: u32,
        line: u8,
        cc: [u8; 32],
        ispeed: u32,
        ospeed: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Winsize {
        row: u16,
        col: u16,
        xpixel: u16,
        ypixel: u16,
    }

    const TCSANOW: c_int = 0;
    const TIOCGWINSZ: c_ulong = 0x5413;
    const VTIME: usize = 5;
    const VMIN: usize = 6;

    unsafe extern "C" {
        fn tcgetattr(fd: c_int, settings: *mut Termios) -> c_int;
        fn tcsetattr(fd: c_int, action: c_int, settings: *const Termios) -> c_int;
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    }

    pub(crate) struct RawMode {
        fd: RawFd,
        original: Termios,
    }

    impl RawMode {
        fn set(&self, settings: &Termios) -> io::Result<()> {
            loop {
                // SAFETY: settings points to a live libc-layout termios. The process
                // retains its standard descriptors for the guard's lifetime.
                if unsafe { tcsetattr(self.fd, TCSANOW, settings) } == 0 {
                    return Ok(());
                }
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
        }
    }

    impl Drop for RawMode {
        fn drop(&mut self) {
            let _ = self.set(&self.original);
        }
    }

    pub(crate) struct Terminal {
        input: RawFd,
        output: RawFd,
    }

    impl Terminal {
        pub(crate) fn detect(input: &StdinLock<'_>, output: &StdoutLock<'_>) -> Option<Self> {
            (input.is_terminal() && output.is_terminal()).then(|| Self {
                input: input.as_raw_fd(),
                output: output.as_raw_fd(),
            })
        }

        pub(crate) fn raw(&self) -> io::Result<RawMode> {
            self.configure(true)
        }

        pub(crate) fn screen_raw(&self) -> io::Result<RawMode> {
            self.configure(false)
        }

        fn configure(&self, editor: bool) -> io::Result<RawMode> {
            let mut original = Termios::default();
            loop {
                // SAFETY: original is a writable libc-layout termios; tcgetattr
                // returns an error if the REPL's stdin fd is no longer a tty.
                if unsafe { tcgetattr(self.input, &mut original) } == 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
            // Linux cfmakeraw flags. Handle Ctrl+C/Ctrl+D in the editor rather
            // than letting the line discipline signal/consume those bytes.
            let mut raw = original;
            raw.iflag &= !0o2753; // IGNBRK | BRKINT | PARMRK | ISTRIP | INLCR | IGNCR | ICRNL | IXON
            raw.oflag &= !0o1; // OPOST
            raw.lflag &= !0o100113; // ECHO | ECHONL | ICANON | ISIG | IEXTEN
            // Retain baud rate, parity and word size on an existing serial console.
            if editor {
                raw.cflag = (raw.cflag & !0o460) | 0o60;
            }
            raw.cc[VMIN] = 1;
            raw.cc[VTIME] = 0;
            let guard = RawMode {
                fd: self.input,
                original,
            };
            guard.set(&raw)?;
            Ok(guard)
        }

        pub(crate) fn size(&self) -> Size {
            let mut size = Winsize::default();
            // SAFETY: TIOCGWINSZ takes a pointer to a writable winsize, and
            // output is the fd of the REPL's locked stdout.
            if unsafe { ioctl(self.output, TIOCGWINSZ, &mut size as *mut Winsize) } == 0
                && size.row != 0
                && size.col != 0
            {
                Size {
                    rows: size.row.into(),
                    cols: size.col.into(),
                }
            } else {
                Size { rows: 24, cols: 80 }
            }
        }
    }
}

#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
pub(crate) use linux::{RawMode, Terminal};

#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
pub(crate) enum Terminal {}

#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
impl Terminal {
    pub(crate) fn detect(_: &StdinLock<'_>, _: &StdoutLock<'_>) -> Option<Self> {
        None
    }

    pub(crate) fn raw(&self) -> io::Result<Self> {
        match *self {}
    }

    pub(crate) fn size(&self) -> Size {
        match *self {}
    }
}

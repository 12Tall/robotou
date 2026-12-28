//! JX 0.14 uses a plain line REPL when only stdin is a terminal. Keep stdout
//! and diagnostics on separate pipes. No source files, replay or injected JX.
use super::*;
use nix::{
    fcntl::{fcntl, FcntlArg, FdFlag, OFlag},
    poll::{poll, PollFd, PollFlags, PollTimeout},
    pty::openpty,
    sys::termios::{cfmakeraw, tcgetattr, tcsetattr, SetArg},
};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::AsFd,
    process::{Child, ChildStderr, ChildStdout, Command, Stdio},
    sync::mpsc::{Receiver, SyncSender},
};

const LIMIT: usize = 512 * 1024;

pub(super) fn spawn(
    dir: &Path,
    jobs: Receiver<String>,
    tx: SyncSender<Value>,
) -> io::Result<Child> {
    let pair = openpty(None, None)?;
    let mut attrs = tcgetattr(&pair.slave)?;
    cfmakeraw(&mut attrs);
    tcsetattr(&pair.slave, SetArg::TCSANOW, &attrs)?;
    for fd in [&pair.master, &pair.slave] {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    }
    let binary = std::env::var_os("ROBOTOU_JX")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| "jx".into());
    let mut child = Command::new(binary)
        .arg("repl")
        .env("NO_COLOR", "1")
        .current_dir(dir)
        .stdin(Stdio::from(pair.slave))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut repl = Repl {
        input: File::from(pair.master),
        out: child.stdout.take().unwrap(),
        err: child.stderr.take().unwrap(),
    };
    std::thread::spawn(move || -> io::Result<()> {
        fcntl(&repl.err, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        repl.prompt(&mut vec![], &mut vec![])?;
        for (n, source) in jobs.iter().enumerate() {
            let result = repl.cell(&source, n + 1)?;
            if tx.send(result).is_err() {
                break;
            }
        }
        Ok(())
    });
    Ok(child)
}

struct Repl {
    input: File,
    out: ChildStdout,
    err: ChildStderr,
}

impl Repl {
    fn diagnostics(&mut self, errors: &mut Vec<u8>) -> io::Result<()> {
        let mut chunk = [0; 4096];
        loop {
            match self.err.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(n) => errors.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            }
            if errors.len() > LIMIT {
                return Err(io::Error::other("JX diagnostic limit"));
            }
        }
    }

    // Only a prompt at the start of a line ends a submission. The continuation
    // prompt keeps the current definition open until its closing line arrives.
    fn prompt(&mut self, out: &mut Vec<u8>, errors: &mut Vec<u8>) -> io::Result<bool> {
        let mut bytes = [0; 8192];
        loop {
            let mut fds = [
                PollFd::new(self.out.as_fd(), PollFlags::POLLIN),
                PollFd::new(self.err.as_fd(), PollFlags::POLLIN),
            ];
            poll(&mut fds, PollTimeout::NONE)?;
            let ready = fds[0].revents().is_some_and(|f| !f.is_empty());
            if !ready {
                self.diagnostics(errors)?;
                continue;
            }
            let n = self.out.read(&mut bytes)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            out.extend_from_slice(&bytes[..n]);
            if out.len() > LIMIT + 4 {
                return Err(io::Error::other("JX output limit"));
            }
            let last = out.rsplit(|c| *c == b'\n').next().unwrap_or_default();
            if last == b"> " || last == b"... " {
                let more = last.len() == 4;
                out.truncate(out.len() - last.len());
                self.diagnostics(errors)?;
                return Ok(more);
            }
        }
    }

    fn cell(&mut self, source: &str, count: usize) -> io::Result<Value> {
        let mut stdout = Vec::new();
        let mut errors = Vec::new();
        let mut more = false;
        for line in source.lines() {
            if !more && matches!(line.trim(), ".exit" | "?" | ".help") {
                errors.extend_from_slice(b"REPL commands are unavailable in a notebook");
                break;
            }
            writeln!(self.input, "{line}")?;
            more = self.prompt(&mut stdout, &mut errors)?;
            if !errors.is_empty() {
                break;
            }
        }
        let mut outputs = Vec::new();
        if !stdout.is_empty() {
            outputs.push(json!({"output_type":"stream","name":"stdout","text":String::from_utf8_lossy(&stdout)}));
        }
        if more {
            errors.extend_from_slice(b"Incomplete JX cell. The session was reset.");
        }
        if !errors.is_empty() {
            let message = String::from_utf8_lossy(&errors);
            outputs.push(
                json!({"output_type":"error","ename":"JX","evalue":message.trim(),"traceback":[]}),
            );
        }
        Ok(json!({"execution_count":count,"outputs":outputs,"reset":more}))
    }
}

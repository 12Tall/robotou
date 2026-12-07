//! Programs that talk over their standard streams (language servers, the debug adapter), started
//! by a robotou server: on a host (M8-4b), on the connection the workspace's files use, or on this
//! machine (M10-4).

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use robotou_lsp::process::{Process, Started};
use robotou_server::proto::Signal;
use robotou_server::{Channel, ChannelEvent};

use crate::HostLink;

/// Starts `argv` on the host in `root` (as SFTP names it: `/C:/p` on Windows). On a Unix host it
/// runs under the login shell, so the user's PATH (`~/.cargo/bin` and the like) finds it, as in
/// the terminal; on Windows the server finds it on its PATH, trying `<name>.cmd` too (how npm
/// installs language servers).
pub fn start_on_host(
    link: &HostLink,
    argv: &[String],
    root: &str,
    windows: bool,
) -> io::Result<Started> {
    let cwd = crate::server_files::host_root(root);
    let process = if windows {
        spawn(link, argv, &cwd, true, false)?
    } else {
        let words: Vec<&str> = argv.iter().map(String::as_str).collect();
        let line = crate::quote::sh_command(&words);
        let shell = ["sh", "-c", "exec \"${SHELL:-sh}\" -lc \"$1\"", "sh", &line]
            .map(String::from)
            .to_vec();
        spawn(link, &shell, &cwd, false, false)?
    };
    Ok(started(process))
}

/// Starts `argv` on this machine in `cwd`, through its server on `link`, which gives it robotou's
/// environment: no login shell is needed to find it. It is called on the UI's thread, so it waits
/// at most [`START_LIMIT`]; a program that starts later is stopped.
pub fn start_here(
    link: &Arc<HostLink>,
    argv: &[String],
    cwd: &std::path::Path,
) -> io::Result<Started> {
    // The server is in a folder of its own.
    let cwd = std::path::absolute(cwd)?;
    let cwd = cwd
        .to_str()
        .ok_or_else(|| io::Error::other(format!("{} is not valid Unicode", cwd.display())))?
        .to_string();
    let (link, argv) = (Arc::clone(link), argv.to_vec());
    within(START_LIMIT, move || {
        spawn(&link, &argv, &cwd, cfg!(windows), true)
    })
    .map(started)
}

/// How long the start of a program on this machine may take.
const START_LIMIT: Duration = Duration::from_secs(10);

/// The program that `start` gives, when it does within `limit`; one that comes later is stopped.
fn within(
    limit: Duration,
    start: impl FnOnce() -> io::Result<robotou_server::Process> + Send + 'static,
) -> io::Result<robotou_server::Process> {
    // Nothing is held in the channel: a program is taken at once, or comes back as not sent.
    let (tx, rx) = std::sync::mpsc::sync_channel(0);
    std::thread::spawn(move || {
        if let Err(std::sync::mpsc::SendError(Ok(late))) = tx.send(start()) {
            let late: robotou_server::Process = late;
            let _ = late.signal(Signal::Kill);
        }
    });
    rx.recv_timeout(limit).unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the robotou server does not answer",
        ))
    })
}

/// Starts `argv` in `cwd`, on Windows trying `<name>.cmd` too.
fn spawn(
    link: &HostLink,
    argv: &[String],
    cwd: &str,
    windows: bool,
    wait_for_link: bool,
) -> io::Result<robotou_server::Process> {
    let start = |argv: &[String]| {
        if wait_for_link {
            link.with_once(|c| c.spawn(argv, cwd, &Default::default()))
        } else {
            link.try_with_once(|c| c.spawn(argv, cwd, &Default::default()))
        }
    };
    match start(argv) {
        Err(e) if windows && e.kind() == io::ErrorKind::NotFound && !argv.is_empty() => {
            let mut again = argv.to_vec();
            again[0] = format!("{}.cmd", argv[0]);
            start(&again).map_err(|_| e)
        }
        other => other,
    }
}

/// The streams and handle of `process`.
pub fn started(process: robotou_server::Process) -> Started {
    let ended = Arc::new(AtomicBool::new(false));
    Started {
        stdout: Box::new(ChannelReader::new(
            process.channel.clone(),
            Some(Arc::clone(&ended)),
        )),
        stdin: Box::new(ChannelWriter(process.channel.clone())),
        stderr: Some(Box::new(ChannelReader::new(process.stderr.clone(), None))),
        process: Box::new(OnHost { process, ended }),
    }
}

/// What a channel carries, read as a stream; it ends when the channel closes or the connection
/// ends, and then `ended` is set.
struct ChannelReader {
    channel: Channel,
    ended: Option<Arc<AtomicBool>>,
    held: Vec<u8>,
    at: usize,
    done: bool,
}

impl ChannelReader {
    fn new(channel: Channel, ended: Option<Arc<AtomicBool>>) -> ChannelReader {
        ChannelReader {
            channel,
            ended,
            held: Vec::new(),
            at: 0,
            done: false,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at >= self.held.len() {
            if self.done {
                return Ok(0);
            }
            match self.channel.recv() {
                Ok(Some(ChannelEvent::Data(data))) => {
                    self.held = data;
                    self.at = 0;
                }
                Ok(Some(ChannelEvent::Closed(_)) | None) | Err(_) => {
                    self.done = true;
                    if let Some(ended) = &self.ended {
                        ended.store(true, Ordering::SeqCst);
                    }
                }
            }
        }
        let n = buf.len().min(self.held.len() - self.at);
        buf[..n].copy_from_slice(&self.held[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// The program's input; dropping it ends the input.
struct ChannelWriter(Channel);

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.send(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for ChannelWriter {
    fn drop(&mut self) {
        let _ = self.0.close();
    }
}

/// A program on the host, as a [`Process`].
struct OnHost {
    process: robotou_server::Process,
    ended: Arc<AtomicBool>,
}

impl Process for OnHost {
    fn ended(&mut self) -> io::Result<bool> {
        Ok(self.ended.load(Ordering::SeqCst) || self.process.channel.client().is_closed())
    }

    fn kill(&mut self) {
        if !self.ended().unwrap_or(true) {
            let _ = self.process.signal(Signal::Kill);
        }
    }
}

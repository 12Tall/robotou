//! Programs that talk over their standard streams (language servers, the debug adapter),
//! started on a host by its robotou server (M8-4b) on the connection the workspace's files use.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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
    let spawn = |argv: &[String]| link.with(|c| c.spawn(argv, &cwd, &Default::default()));
    let process = if windows {
        match spawn(argv) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && !argv.is_empty() => {
                let mut again = argv.to_vec();
                again[0] = format!("{}.cmd", argv[0]);
                spawn(&again).map_err(|_| e)?
            }
            other => other?,
        }
    } else {
        let words: Vec<&str> = argv.iter().map(String::as_str).collect();
        let line = crate::quote::sh_command(&words);
        let shell = ["sh", "-c", "exec \"${SHELL:-sh}\" -lc \"$1\"", "sh", &line]
            .map(String::from)
            .to_vec();
        spawn(&shell)?
    };
    Ok(started(process))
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

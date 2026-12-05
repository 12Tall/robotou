//! Talking to a server: the handshake, requests, and showing one session.

use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use interprocess::local_socket::{prelude::*, Stream};
use serde_json::Value;

use crate::place::Place;
use crate::proto::{
    read_frame, write_frame, Event, Frame, Hello, Kind, Op, Reply, Request, SessionInfo, Welcome,
    VERSION,
};

/// How long a server just started has to begin accepting.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// A connection to a server.
pub struct Client {
    stream: Stream,
    next_id: u64,
}

fn other(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

impl Client {
    /// Connects to the server at `place`. An error of kind `NotFound` or `ConnectionRefused`
    /// means no server runs there.
    pub fn connect(place: &Place) -> io::Result<Client> {
        let stream = Stream::connect(place.name()?)?;
        let token = place.read_token().unwrap_or_default();
        // Named pipes have no timeouts: there the handshake waits as long as it takes.
        let _ = stream.set_recv_timeout(Some(Duration::from_secs(10)));
        write_frame(
            &mut &stream,
            &Frame::json(
                Kind::Hello,
                &Hello {
                    version: VERSION,
                    token,
                },
            ),
        )?;
        let welcome: Welcome = match read_frame(&mut &stream)? {
            Some(frame) if frame.kind == Kind::Welcome => frame.parse()?,
            _ => return Err(other("the server did not answer")),
        };
        if let Some(error) = welcome.error {
            return Err(other(format!("the server refused: {error}")));
        }
        let _ = stream.set_recv_timeout(None);
        Ok(Client { stream, next_id: 1 })
    }

    /// Connects to the server at `place`, starting it from `exe` (`exe server run`) when none
    /// answers.
    pub fn connect_or_start(place: &Place, exe: &Path) -> io::Result<Client> {
        match Client::connect(place) {
            Ok(client) => return Ok(client),
            Err(e) if !no_server(&e) => return Err(e),
            Err(_) => {}
        }
        start(place, exe)?;
        let since = Instant::now();
        loop {
            match Client::connect(place) {
                Ok(client) => return Ok(client),
                Err(e) if no_server(&e) && since.elapsed() < START_TIMEOUT => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn send_request(&mut self, op: Op) -> io::Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        write_frame(
            &mut &self.stream,
            &Frame::json(Kind::Request, &Request { id, op }),
        )?;
        Ok(id)
    }

    /// Sends `op` and waits for its answer.
    pub fn request(&mut self, op: Op) -> io::Result<Value> {
        let id = self.send_request(op)?;
        loop {
            let frame = read_frame(&mut &self.stream)?.ok_or_else(|| other("the server went"))?;
            if frame.kind != Kind::Reply {
                continue;
            }
            let reply: Reply = frame.parse()?;
            if reply.id != id {
                continue;
            }
            return match (reply.ok, reply.error) {
                (_, Some(error)) => Err(other(error.message)),
                (ok, None) => Ok(ok.unwrap_or(Value::Null)),
            };
        }
    }

    /// The sessions running.
    pub fn list(&mut self) -> io::Result<Vec<SessionInfo>> {
        serde_json::from_value(self.request(Op::List)?).map_err(io::Error::other)
    }

    /// Ends the session `name`.
    pub fn kill(&mut self, name: &str) -> io::Result<()> {
        self.request(Op::Kill {
            name: name.to_string(),
        })
        .map(drop)
    }

    /// Ends every session and the server.
    pub fn stop(&mut self) -> io::Result<()> {
        self.request(Op::Stop).map(drop)
    }

    /// Shows the session `name` (made in `cwd` with `shell`, the default shell when empty, if it
    /// is not there). The first output is its current screen.
    pub fn attach(
        mut self,
        name: &str,
        cwd: &str,
        shell: &str,
        rows: u16,
        cols: u16,
    ) -> io::Result<Attached> {
        self.request(Op::Attach {
            name: name.to_string(),
            cwd: cwd.to_string(),
            shell: shell.to_string(),
            rows,
            cols,
        })?;
        Ok(Attached {
            stream: Arc::new(self.stream),
            write: Arc::new(Mutex::new(self.next_id)),
        })
    }
}

/// Whether `e` says that no server is listening.
pub fn no_server(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

/// What an attached session sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    Output(Vec<u8>),
    Exited(u32),
}

/// A connection showing one session. Cloning it gives another handle on the same connection,
/// so one thread can read while others write.
#[derive(Clone)]
pub struct Attached {
    stream: Arc<Stream>,
    /// Held while writing a frame; holds the next request id.
    write: Arc<Mutex<u64>>,
}

impl Attached {
    fn send(&self, frame: &Frame) -> io::Result<()> {
        let _guard = self.write.lock().unwrap_or_else(|e| e.into_inner());
        write_frame(&mut &*self.stream, frame)
    }

    /// Types `bytes` into the session.
    pub fn input(&self, bytes: &[u8]) -> io::Result<()> {
        self.send(&Frame::new(Kind::Input, bytes.to_vec()))
    }

    /// Tells the session its new size. The reply is skipped by [`Attached::next`].
    pub fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
        let mut next = self.write.lock().unwrap_or_else(|e| e.into_inner());
        let id = *next;
        *next += 1;
        write_frame(
            &mut &*self.stream,
            &Frame::json(
                Kind::Request,
                &Request {
                    id,
                    op: Op::Resize { rows, cols },
                },
            ),
        )
    }

    /// The next output or the session's end. `None` when the server went away.
    pub fn next(&self) -> io::Result<Option<Incoming>> {
        loop {
            let Some(frame) = read_frame(&mut &*self.stream)? else {
                return Ok(None);
            };
            match frame.kind {
                Kind::Output => return Ok(Some(Incoming::Output(frame.body))),
                Kind::Event => match frame.parse::<Event>()? {
                    Event::Exited { code } => return Ok(Some(Incoming::Exited(code))),
                },
                _ => continue,
            }
        }
    }
}

/// Starts `exe server run --dir <place>` apart from this process and its terminal, so it
/// outlives both.
fn start(place: &Place, exe: &Path) -> io::Result<()> {
    let mut command = Command::new(exe);
    command
        .arg("server")
        .arg("run")
        .arg("--dir")
        .arg(place.dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // A session of its own, without a controlling terminal: the hangup of the terminal it
        // was started from does not reach it.
        // SAFETY: setsid is async-signal-safe and touches no memory of this process.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn().map(drop)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        // Out of robotou's job too where that is allowed, so closing robotou spares it.
        command.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB);
        match command.spawn() {
            Ok(_) => Ok(()),
            Err(_) => {
                command.creation_flags(flags);
                command.spawn().map(drop)
            }
        }
    }
}

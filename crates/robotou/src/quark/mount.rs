//! Mount protocol. The helper receives metadata and requests operations by
//! inode. It cannot supply a cloud ID, local path, or command to the client.
use super::{drive, App, Drive, Entry, Error, Result, Staged, Target};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError},
    Arc,
};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::usb_drive;

const HELLO: &[u8; 4] = b"RQD1";
const READY: &[u8; 4] = b"OPEN";
const CHUNK: u32 = 1024 * 1024;
const POLL: Duration = Duration::from_millis(100);
pub(super) const LOCATION: &str = "~/Robotou-Quark";

#[derive(Serialize, Deserialize)]
struct Node {
    parent: u32,
    name: String,
    size: u64,
    dir: bool,
}

mod store;
pub(super) use store::recovery;
use store::Source;
const RW_HELLO: &[u8; 4] = b"RQW2";

pub(super) enum Event {
    Ready,
    Failed(Option<std::path::PathBuf>),
}

pub(crate) struct Mount {
    target: Target,
    stop: Arc<AtomicBool>,
    events: Receiver<Result<Event>>,
    pub ready: bool,
    pub writable: bool,
    pub label: String,
}

impl Drop for Mount {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn ssh_command(
    ssh: &robotou_remote::OpenSsh,
    destination: &str,
    writable: bool,
) -> Result<Command> {
    robotou_remote::ssh::check_destination(destination).map_err(|_| Error::Destination)?;
    // Fixed command only. No cloud names, workspace paths or user input in the shell.
    let helper = if writable {
        r#"exec "$HOME/.robotou/bin/robotou" __quark_mount_rw_v2"#
    } else {
        r#"exec "$HOME/.robotou/bin/robotou" __quark_mount_v1"#
    };
    let mut cmd = Command::new(&ssh.options.program);
    cmd.args(ssh.args(destination, helper));
    Ok(cmd)
}

impl Mount {
    pub(super) fn start(app: &App, item: Entry, target: Target, writable: bool) -> Result<Self> {
        let mut cmd = if let Some(host) = &target.remote {
            if host.windows {
                return Err(Error::Mount);
            }
            let ssh = app.remote.transport.open_ssh().ok_or(Error::Mount)?;
            ssh_command(ssh, &host.destination, writable)?
        } else {
            if !cfg!(target_os = "linux") {
                return Err(Error::Mount);
            }
            let mut cmd = Command::new(std::env::current_exe().map_err(|_| Error::Mount)?);
            cmd.arg(if writable {
                "__quark_mount_rw_v2"
            } else {
                "__quark_mount_v1"
            });
            cmd
        };
        let label = format!("{} → {}", item.name, target.mount_label());
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let (tx, events) = mpsc::sync_channel(8);
        std::thread::Builder::new()
            .name("quark-mount".into())
            .spawn(move || {
                let run = || {
                    let client = drive::connect()?;
                    let mut child = cmd
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .map_err(|_| Error::Mount)?;
                    let result = serve(
                        &mut child,
                        client.as_ref(),
                        item,
                        &cancel,
                        writable,
                        |event| {
                            let _ = tx.try_send(Ok(event));
                        },
                    );
                    // Dropping stdin tells both local and SSH helpers to unmount.
                    let until = Instant::now() + Duration::from_secs(3);
                    while child.try_wait().ok().flatten().is_none() && Instant::now() < until {
                        std::thread::sleep(POLL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    result
                };
                let _ = tx.send(Err(run().err().unwrap_or(Error::Mount)));
            })
            .map_err(|_| Error::Local)?;
        Ok(Self {
            target,
            stop,
            events,
            ready: false,
            writable,
            label,
        })
    }

    pub(super) fn poll(&mut self, app: &App) -> Result<Option<Event>> {
        if !self.target.same_workspace(app) {
            return Err(Error::Destination);
        }
        match self.events.try_recv() {
            Ok(event) => {
                let event = event?;
                if matches!(event, Event::Ready) {
                    self.ready = true;
                }
                Ok(Some(event))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(Error::Mount),
        }
    }
}

// One request at a time. Bound both queues, including when an SSH peer stops reading.
fn serve(
    child: &mut Child,
    drive: &dyn Drive,
    item: Entry,
    stop: &AtomicBool,
    writable: bool,
    report: impl Fn(Event),
) -> Result<()> {
    let output = child.stdout.take().ok_or(Error::Mount)?;
    let input = child.stdin.take().ok_or(Error::Mount)?;
    exchange(output, input, drive, item, stop, writable, report)
}

fn exchange(
    mut output: impl Read + Send + 'static,
    mut input: impl Write + Send + 'static,
    drive: &dyn Drive,
    item: Entry,
    stop: &AtomicBool,
    writable: bool,
    report: impl Fn(Event),
) -> Result<()> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("quark-read".into())
        .spawn(move || {
            for len in [4, 4].into_iter().chain(std::iter::repeat(16)) {
                let mut packet = [0u8; 16];
                if output.read_exact(&mut packet[..len]).is_err() {
                    break;
                }
                let mut payload = Vec::new();
                if len == 16 && packet[0] >> 4 != 0 {
                    let count = u32::from_be_bytes(packet[12..].try_into().unwrap());
                    if !writable || count > CHUNK {
                        break;
                    }
                    payload.resize(count as usize, 0);
                    if output.read_exact(&mut payload).is_err() {
                        break;
                    }
                }
                if tx.send((packet, payload)).is_err() {
                    break;
                }
            }
        })
        .map_err(|_| Error::Local)?;
    let (send, writes) = mpsc::sync_channel::<Vec<u8>>(1);
    std::thread::Builder::new()
        .name("quark-write".into())
        .spawn(move || {
            for frame in writes {
                if input.write_all(&frame).and_then(|_| input.flush()).is_err() {
                    break;
                }
            }
        })
        .map_err(|_| Error::Local)?;
    let receive = |deadline: Option<Instant>| loop {
        if stop.load(Ordering::Acquire) {
            return Err(Error::Interrupted);
        }
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(Error::Mount);
        }
        match rx.recv_timeout(POLL) {
            Ok(packet) => return Ok(packet),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Err(Error::Mount),
        }
    };
    let handshake = || receive(Some(Instant::now() + Duration::from_secs(30)));
    if &handshake()?.0[..4] != if writable { RW_HELLO } else { HELLO } {
        return Err(Error::Mount);
    }
    let (mut source, nodes) = Source::inventory(drive, item, stop)?;
    let mut manifest = serde_json::to_vec(&nodes).map_err(|_| Error::Protocol)?;
    manifest.push(b'\n');
    send.try_send(manifest).map_err(|_| Error::Mount)?;
    if &handshake()?.0[..4] != READY {
        return Err(Error::Mount);
    }
    report(Event::Ready);
    loop {
        let (request, payload) = receive(None)?;
        let mutation = request[0] >> 4 != 0;
        let bytes = if mutation && writable {
            source.mutate(drive, stop, request, &payload)
        } else {
            source.read(drive, stop, request)
        };
        if mutation && bytes.is_err() {
            report(Event::Failed(source.draft_path(request)));
        }
        let mut frame = bytes
            .as_ref()
            .map_or(u32::MAX, |buf| buf.len() as u32)
            .to_be_bytes()
            .to_vec();
        match bytes {
            Ok(data) => frame.extend_from_slice(&data),
            Err(Error::Protocol) if !mutation => return Err(Error::Protocol),
            Err(_) => (),
        }
        send.try_send(frame).map_err(|_| Error::Mount)?;
    }
}

pub(crate) fn helper(writable: bool) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        linux::run(writable)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = writable;
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

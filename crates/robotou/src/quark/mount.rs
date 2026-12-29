//! Mount protocol. The helper receives metadata and requests operations by
//! inode. It cannot supply a cloud ID, local path, or command to the client.
use super::{drive, App, Drive, Entry, Error, Result, Staged, Target};
pub(super) mod wire;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError},
    Arc,
};
use std::time::{Duration, Instant};
use wire::*;

#[cfg(target_os = "linux")]
mod linux;
mod shared;
#[cfg(target_os = "linux")]
pub(crate) use linux::usb_drive;

#[cfg(target_os = "linux")]
pub(crate) fn workspace_helper() -> std::io::Result<()> {
    linux::workspace()
}

// Never pass workspace paths via a remote shell. A workspace helper validates
// the length-prefixed root before sending its greeting. Only then create folders.
enum Root {
    Selected(Entry),
    Workspace(PathBuf),
}

impl From<Entry> for Root {
    fn from(value: Entry) -> Self {
        Self::Selected(value)
    }
}

enum Helpers {
    Commands(Vec<Command>),
    Workspace(robotou_server::Client),
}

impl From<Vec<Command>> for Helpers {
    fn from(commands: Vec<Command>) -> Self {
        Self::Commands(commands)
    }
}

// Run through the same server channel as Files. Starting a separate batch
// SSH login loses the workspace's route and can fail after a successful login.
// Pass the bundled bridge as a literal argument and the path only over stdin.
fn workspace_program() -> Vec<String> {
    use sha2::{Digest, Sha256};
    let bytes = robotou_quark_addon::WORKSPACE_HELPER;
    let script = concat!(
        r#"bin="$HOME/.robotou/bin/robotou"; "#,
        r#"version=$("$bin" --version </dev/null) || { printf '!VER'; exit 1; }; "#,
        // The server kills a command's process group when the connection
        // ends. Let the FUSE session receive pipe EOF and unmount normally.
        // No background job: setsid waits and keeps the same stdio pipes.
        r#"helper() { if test -x /usr/bin/setsid; then exec /usr/bin/setsid -w "$@"; fi; exec "$@"; }; "#,
        r#"release=${version%% (*}; case "$release" in 'robotou 0.10.5-linux.1'[0-8]) "#,
        r#"if test -n "$2" && test -x /usr/bin/python3 && test "$(uname -m)" = x86_64; then "#,
        r#"helper /usr/bin/python3 -I -S -c "$1" "$bin" "$2" "${release##*.}"; fi ;; esac; "#,
        r#"case "$release" in 'robotou 0.10.5-linux.1'[012]) "#,
        r#"test -x /usr/bin/python3 || { printf '!PY3'; exit 1; }; "#,
        r#"printf PATH; helper /usr/bin/python3 -I -S -c "$1" "$bin" ;; "#,
        r#"'robotou 0.10.5-linux.'*) test "${release##*.}" -ge 13 2>/dev/null && "#,
        r#"{ printf PATH; helper "$bin" __quark_workspace_v1; } ;; esac; "#,
        // Development builds can implement the protocol before the package
        // version changes. Unknown versions must explicitly advertise support.
        r#"probe=$("$bin" --version --quark-workspace </dev/null 2>/dev/null) && "#,
        r#"test "$probe" = __quark_workspace_v1 && { printf PATH; helper "$bin" __quark_workspace_v1; }; "#,
        r#"printf '!VER'; exit 1"#,
    );
    let hash = if bytes.is_empty() {
        String::new()
    } else {
        format!("{:x}", Sha256::digest(bytes))
    };
    vec![
        "/bin/sh".into(),
        "-c".into(),
        script.into(),
        "quark".into(),
        include_str!("mount/legacy.py").into(),
        hash,
    ]
}

// Older Linux helpers reject utimens before the controller sees it. Negotiate
// before sending the workspace root, under the same cancellation as the mount.
fn prepare_remote<R: Read + Send + 'static, W: Write + Send + 'static>(
    mut output: R,
    mut input: W,
    stop: &AtomicBool,
) -> Result<(R, W)> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("quark-helper".into())
        .spawn(move || {
            let run = || {
                let mut word = [0; 4];
                output
                    .read_exact(&mut word)
                    .map_err(|_| Error::MountHelper)?;
                let bytes = robotou_quark_addon::WORKSPACE_HELPER;
                match &word {
                    b"PATH" => (),
                    b"PACK" if !bytes.is_empty() => {
                        input
                            .write_all(&(bytes.len() as u32).to_be_bytes())
                            .map_err(|_| Error::MountHelper)?;
                        for chunk in bytes.chunks(32 * 1024) {
                            input.write_all(chunk).map_err(|_| Error::MountHelper)?;
                        }
                        input.flush().map_err(|_| Error::MountHelper)?;
                    }
                    _ => return Err(startup_error(Some(&word), false)),
                }
                Ok((output, input))
            };
            let _ = tx.send(run());
        })
        .map_err(|_| Error::Local)?;
    receive(&rx, stop, Some(Instant::now() + Duration::from_secs(45)))?
}

fn startup_error(word: Option<&[u8; 4]>, ready: bool) -> Error {
    match word {
        Some(DEVICE) => Error::MountDevice,
        Some(BAD_ROOT) => Error::MountRoot,
        Some(BAD_PATH) => Error::MountPath,
        Some(OCCUPIED) => Error::MountBusy,
        Some(NOT_EMPTY) => Error::MountData,
        Some(SESSION) => Error::MountSession,
        Some(b"!VER") => Error::MountVersion,
        Some(b"!OLD") => Error::MountLegacyPath,
        Some(b"!PY3") => Error::MountLegacyPython,
        _ if ready => Error::MountSession,
        _ => Error::MountHelper,
    }
}
pub(super) const LOCATION: &str = "~/Robotou-Quark";

mod store;
pub(super) use store::recovery;
use store::Source;
pub(super) use wire::writable_name;
pub(super) enum Event {
    Ready,
    Failed(String),
}

pub(crate) struct Mount {
    pub(super) target: Target,
    stop: Arc<AtomicBool>,
    events: Receiver<Result<Event>>,
    pub ready: bool,
    pub(super) mode: Mode,
    pub label: String,
}

impl Drop for Mount {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn ssh_command(ssh: &robotou_remote::OpenSsh, destination: &str, mode: Mode) -> Result<Command> {
    robotou_remote::ssh::check_destination(destination).map_err(|_| Error::Destination)?;
    // Fixed command only. No cloud names, workspace paths or user input in the shell.
    let helper = if mode == Mode::SharedWrite {
        r#"exec "$HOME/.robotou/bin/robotou" __quark_shared_rw_v3"#
    } else if mode == Mode::Write {
        r#"exec "$HOME/.robotou/bin/robotou" __quark_mount_rw_v2"#
    } else {
        r#"exec "$HOME/.robotou/bin/robotou" __quark_mount_v1"#
    };
    let mut cmd = Command::new(&ssh.options.program);
    cmd.args(ssh.args(destination, helper));
    Ok(cmd)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Read,
    Write,
    Shared,
    SharedWrite,
}

impl Mode {
    pub(super) fn choices(remote: bool) -> &'static [Self] {
        if remote {
            &[Self::Read, Self::Write, Self::Shared, Self::SharedWrite]
        } else {
            &[Self::Read, Self::Write]
        }
    }
    pub(super) fn shared(self) -> bool {
        matches!(self, Self::Shared | Self::SharedWrite)
    }
}

fn local_helper() -> Result<Command> {
    if !cfg!(target_os = "linux") {
        return Err(Error::Mount);
    }
    // An in-place update can leave current_exe() pointing at a deleted file.
    // On Linux start the very same executable as the running controller.
    #[cfg(target_os = "linux")]
    if std::path::Path::new("/proc/self/exe").is_file() {
        return Ok(Command::new("/proc/self/exe"));
    }
    Ok(Command::new(
        std::env::current_exe().map_err(|_| Error::MountHelper)?,
    ))
}

fn local_command(mode: Mode) -> Result<Command> {
    let mut cmd = local_helper()?;
    cmd.arg(if mode == Mode::SharedWrite {
        "__quark_shared_rw_v3"
    } else if mode == Mode::Write {
        "__quark_mount_rw_v2"
    } else {
        "__quark_mount_v1"
    });
    Ok(cmd)
}

// Only the isolated App rehearsal substitutes an in-memory cloud.
#[cfg(all(test, target_os = "linux"))]
static TEST_CLOUD: AtomicBool = AtomicBool::new(false);

impl Mount {
    pub(super) fn start(app: &App, item: Entry, target: Target, mode: Mode) -> Result<Self> {
        if !Mode::choices(target.can_share()).contains(&mode) {
            return Err(Error::Mount);
        }
        let mut commands = Vec::new();
        if let Some(host) = &target.remote {
            if host.windows {
                return Err(Error::Mount);
            }
            let ssh = app.remote.transport.open_ssh().ok_or(Error::Mount)?;
            commands.push(ssh_command(ssh, &host.destination, mode)?);
        }
        if target.remote.is_none() || mode.shared() {
            commands.push(local_command(mode)?);
        }
        let label = format!("{} → {}", item.name, target.mount_label(mode.shared()));
        Self::launch(commands.into(), target, Root::Selected(item), mode, label)
    }

    pub(super) fn workspace(app: &App, target: Target) -> Result<Self> {
        let helpers = match &target.remote {
            Some(host) if host.windows => return Err(Error::Mount),
            Some(_) => Helpers::Workspace(target.workspace_client(app)?),
            None => {
                let mut cmd = local_helper()?;
                cmd.arg("__quark_workspace_v1");
                Helpers::Commands(vec![cmd])
            }
        };
        let path = target.workspace_root().to_owned();
        let name = super::workspace::name(&path)?;
        let label = format!("Robotou/{name} → .drive");
        Self::launch(helpers, target, Root::Workspace(path), Mode::Write, label)
    }

    fn launch(
        commands: Helpers,
        target: Target,
        item: Root,
        mode: Mode,
        label: String,
    ) -> Result<Self> {
        let writable = matches!(mode, Mode::Write | Mode::SharedWrite);
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let (tx, events) = mpsc::sync_channel(8);
        std::thread::Builder::new()
            .name("quark-mount".into())
            .spawn(move || {
                let run = || {
                    let connect = drive::connect;
                    #[cfg(all(test, target_os = "linux"))]
                    let connect: fn() -> Result<Box<dyn Drive>> =
                        if TEST_CLOUD.load(Ordering::Acquire) {
                            || Ok(Box::new(store::tests::Memory::default()))
                        } else {
                            connect
                        };
                    let client = connect()?;
                    run_helpers(
                        commands,
                        client.as_ref(),
                        item,
                        &cancel,
                        writable,
                        |event| {
                            let _ = tx.try_send(Ok(event));
                        },
                    )
                };
                let _ = tx.send(Err(run().err().unwrap_or(Error::Mount)));
            })
            .map_err(|_| Error::Local)?;
        Ok(Self {
            target,
            stop,
            events,
            ready: false,
            mode,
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

// One lifetime for all helpers, including a partial spawn or handshake failure.
fn run_helpers(
    commands: impl Into<Helpers>,
    drive: &dyn Drive,
    item: impl Into<Root>,
    stop: &Arc<AtomicBool>,
    writable: bool,
    report: impl Fn(Event),
) -> Result<()> {
    let commands = match commands.into() {
        Helpers::Commands(commands) => commands,
        Helpers::Workspace(client) => {
            if stop.load(Ordering::Acquire) {
                return Err(Error::Interrupted);
            }
            let child = client
                .spawn(&workspace_program(), "/", &Default::default())
                .map_err(|_| {
                    if client.is_closed() {
                        Error::MountDisconnected
                    } else {
                        Error::MountHelper
                    }
                })?;
            let mut child = robotou_remote::server_process::started(child);
            if let Some(mut errors) = child.stderr.take() {
                // Drain without displaying or storing remote diagnostic text.
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut errors, &mut std::io::sink());
                });
            }
            let result = prepare_remote(child.stdout, child.stdin, stop)
                .and_then(|stream| exchange(vec![stream], drive, item, stop, writable, report));
            // Dropping the writer sends EOF. Give FUSE and the legacy bridge
            // time to unmount and remove only the paths they created.
            let until = Instant::now() + Duration::from_secs(10);
            while !child.process.ended().unwrap_or(true) && Instant::now() < until {
                std::thread::sleep(POLL);
            }
            child.process.kill();
            return result;
        }
    };
    let mut children = Vec::new();
    let result = (|| {
        for mut cmd in commands {
            if stop.load(Ordering::Acquire) {
                return Err(Error::Interrupted);
            }
            children.push(
                cmd.stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|_| Error::Mount)?,
            );
        }
        serve(&mut children, drive, item, stop, writable, report)
    })();
    // Closing stdin detaches each helper, including SSH. Bound the grace period.
    let until = Instant::now() + Duration::from_secs(3);
    for mut child in children {
        drop(child.stdin.take());
        while child.try_wait().ok().flatten().is_none() && Instant::now() < until {
            std::thread::sleep(POLL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn serve(
    children: &mut [Child],
    drive: &dyn Drive,
    item: impl Into<Root>,
    stop: &Arc<AtomicBool>,
    writable: bool,
    report: impl Fn(Event),
) -> Result<()> {
    let streams = children
        .iter_mut()
        .map(|child| {
            Ok((
                child.stdout.take().ok_or(Error::Mount)?,
                child.stdin.take().ok_or(Error::Mount)?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    exchange(streams, drive, item, stop, writable, report)
}

struct Peer {
    handshake: Receiver<[u8; 4]>,
    send: mpsc::SyncSender<Vec<u8>>,
}

type Request = (usize, [u8; 16], Vec<u8>);

fn peer(
    index: usize,
    mut output: impl Read + Send + 'static,
    mut input: impl Write + Send + 'static,
    writable: bool,
    tx: mpsc::SyncSender<Request>,
    group_stop: Option<Arc<AtomicBool>>,
) -> Result<Peer> {
    let cancel_group = move || {
        if let Some(stop) = &group_stop {
            stop.store(true, Ordering::Release);
        }
    };
    let reader_failed = cancel_group.clone();
    let (hello, handshake) = mpsc::sync_channel(2);
    std::thread::Builder::new()
        .name("quark-read".into())
        .spawn(move || {
            // EOF on either side also interrupts a pending cloud download.
            for _ in 0..2 {
                let mut word = [0; 4];
                if output.read_exact(&mut word).is_err() || hello.send(word).is_err() {
                    reader_failed();
                    return;
                }
            }
            let mut packet = [0u8; 16];
            while output.read_exact(&mut packet).is_ok() {
                let mut payload = Vec::new();
                if packet[0] >> 4 != 0 {
                    let count = u32::from_be_bytes(packet[12..].try_into().unwrap());
                    if !writable || count > CHUNK {
                        break;
                    }
                    payload.resize(count as usize, 0);
                    if output.read_exact(&mut payload).is_err() {
                        break;
                    }
                }
                if tx.send((index, packet, payload)).is_err() {
                    break;
                }
            }
            reader_failed();
        })
        .map_err(|_| Error::Local)?;
    let (send, writes) = mpsc::sync_channel::<Vec<u8>>(1);
    std::thread::Builder::new()
        .name("quark-write".into())
        .spawn(move || {
            for frame in writes {
                if input.write_all(&frame).and_then(|_| input.flush()).is_err() {
                    cancel_group();
                    break;
                }
            }
        })
        .map_err(|_| Error::Local)?;
    Ok(Peer { handshake, send })
}

fn receive<T>(rx: &Receiver<T>, stop: &AtomicBool, deadline: Option<Instant>) -> Result<T> {
    loop {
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
    }
}

// Independent pipes, one validated inventory and one lazy cache. Serialize cloud
// requests and route each reply only to the helper that requested it.
fn exchange(
    streams: Vec<(impl Read + Send + 'static, impl Write + Send + 'static)>,
    drive: &dyn Drive,
    item: impl Into<Root>,
    stop: &Arc<AtomicBool>,
    writable: bool,
    report: impl Fn(Event),
) -> Result<()> {
    let item = item.into();
    let paired_write = writable && streams.len() == 2;
    if !(1..=2).contains(&streams.len()) {
        return Err(Error::Mount);
    }
    let (tx, rx) = mpsc::sync_channel(streams.len());
    let group_stop = (streams.len() == 2).then(|| stop.clone());
    let peers = streams
        .into_iter()
        .enumerate()
        .map(|(i, (output, input))| {
            peer(i, output, input, writable, tx.clone(), group_stop.clone())
        })
        .collect::<Result<Vec<_>>>()?;
    drop(tx);
    if let Root::Workspace(path) = &item {
        let bytes = path.to_str().ok_or(Error::Destination)?.as_bytes();
        if !writable || peers.len() != 1 || !(1..=4096).contains(&bytes.len()) {
            return Err(Error::Destination);
        }
        let mut frame = (bytes.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(bytes);
        peers[0].send.try_send(frame).map_err(|_| Error::Mount)?;
    }
    let workspace = matches!(item, Root::Workspace(_));
    let handshake = |expected: &[u8; 4]| {
        let deadline = Instant::now() + Duration::from_secs(30);
        for p in &peers {
            let word = receive(&p.handshake, stop, Some(deadline));
            if word.as_ref() != Ok(expected) {
                return Err(if workspace {
                    startup_error(word.ok().as_ref(), expected == READY)
                } else {
                    Error::Mount
                });
            }
        }
        Ok(())
    };
    handshake(if paired_write {
        SHARED_HELLO
    } else if writable {
        RW_HELLO
    } else {
        HELLO
    })?;
    let item = match item {
        Root::Selected(item) => item,
        Root::Workspace(path) => {
            store::workspace_folder(drive, stop, super::workspace::name(&path)?)?
        }
    };
    let (mut source, nodes) = Source::inventory(drive, item, stop)?;
    let mut manifest = serde_json::to_vec(&nodes).map_err(|_| Error::Protocol)?;
    manifest.push(b'\n');
    for p in &peers {
        p.send
            .try_send(manifest.clone())
            .map_err(|_| Error::Mount)?;
    }
    handshake(READY)?;
    let mut shared = shared::Shared::default();
    report(Event::Ready);
    loop {
        let (index, request, payload) = receive(&rx, stop, None)?;
        let mutation = request[0] >> 4 != 0;
        let bytes = if mutation && paired_write {
            shared.change(index, &mut source, drive, stop, request, &payload)
        } else if mutation && writable {
            source.mutate(drive, stop, request, &payload)
        } else {
            source.read(drive, stop, request)
        };
        let size = match &bytes {
            Ok(data) => data.len() as u32,
            Err(Error::Busy) if paired_write => BUSY_FRAME,
            Err(err) => {
                if mutation && u32::from(request[0] >> 4) < SYNC {
                    let op = match u32::from(request[0] >> 4) {
                        MKDIR => "mkdir",
                        CREATE => "create",
                        WRITE => "write",
                        COMMIT => "flush",
                        RESIZE => "truncate",
                        RENAME => "rename",
                        UNLINK => "unlink",
                        RMDIR => "rmdir",
                        _ => "FUSE",
                    };
                    let mut warning =
                        format!("{} · {op} · {}", super::tr("Quark Drive"), err.text());
                    if let Some(path) = source.draft_path(request) {
                        warning.push_str(&format!(
                            "  {}  {}",
                            super::tr("Local draft"),
                            path.display()
                        ));
                    }
                    report(Event::Failed(warning));
                }
                u32::MAX
            }
        };
        let mut frame = size.to_be_bytes().to_vec();
        match bytes {
            Ok(data) => frame.extend_from_slice(&data),
            Err(Error::Protocol) if !mutation => return Err(Error::Protocol),
            Err(_) => (),
        }
        peers[index]
            .send
            .try_send(frame)
            .map_err(|_| Error::Mount)?;
    }
}

pub(crate) fn helper(writable: bool, shared: bool) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        linux::run(writable, shared)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (writable, shared);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

#[cfg(feature = "desktop")]
pub(crate) fn save_background(client: &robotou_quark_addon::Client, bytes: &[u8]) -> bool {
    store::save_background(client, bytes).is_ok()
}

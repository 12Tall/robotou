//! Unprivileged serial and filesystem sharing. The peer only sees a byte stream
//! or read requests by manifest index. It never selects a local path.
use super::*;
use robotou_remote::usb::ShareTarget;
use robotou_server::client::{Channel, ChannelEvent};
use serial2::SerialPort;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Source {
    Serial(PathBuf, u32),
    Drive(PathBuf, u64),
}

impl Source {
    pub(super) fn label(&self) -> String {
        match self {
            Self::Serial(port, speed) => {
                format!("{} · {} · {speed} 8N1", tr("Serial"), port.display())
            }
            Self::Drive(path, _) => format!("{} · {}", tr("Read-only drive"), path.display()),
        }
    }
}

fn drive(line: &str, device: &Path) -> Option<Source> {
    let mut fields = line.split_ascii_whitespace();
    let dev = fields.nth(2)?;
    if fields.next()? != "/" {
        return None;
    }
    let path = PathBuf::from(fields.next()?.replace("\\040", " ").replace("\\134", "\\"));
    if !["/media", "/mnt", "/run/media"]
        .iter()
        .any(|dir| path.starts_with(dir))
        || path.to_str()?.chars().any(char::is_control)
    {
        return None;
    }
    let sys = fs::canonicalize(format!("/sys/dev/block/{dev}")).ok()?;
    if !sys.starts_with(device) {
        return None;
    }
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_dir() || format!("{}:{}", libc::major(meta.dev()), libc::minor(meta.dev())) != dev {
        return None;
    }
    Some(Source::Drive(path, meta.dev()))
}

pub(super) fn sources(d: &UsbDevice) -> Vec<Source> {
    if !d.incarnation.reusable() || matches!(d.safety, Safety::ForeignExport) {
        return vec![];
    }
    let Ok(device) = fs::canonicalize(format!("/sys/bus/usb/devices/{}", d.busid)) else {
        return vec![];
    };
    let mut result = Vec::new();
    if let Ok(ports) = fs::read_dir("/sys/class/tty") {
        for port in ports.flatten() {
            let name = port.file_name();
            let Some(n) = name.to_str() else {
                continue;
            };
            if !["ttyUSB", "ttyACM"].iter().any(|prefix| {
                n.strip_prefix(prefix)
                    .is_some_and(|suffix| suffix.parse::<u32>().is_ok())
            }) {
                continue;
            }
            if port
                .path()
                .canonicalize()
                .is_ok_and(|p| p.starts_with(&device))
            {
                for baud in [115200, 9600, 57600, 38400, 19200] {
                    result.push(Source::Serial(Path::new("/dev").join(n), baud));
                }
            }
        }
    }
    if let Ok(mounts) = fs::read_to_string("/proc/self/mountinfo") {
        result.extend(mounts.lines().filter_map(|line| drive(line, &device)));
    }
    result
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

pub(crate) fn serial_helper() -> io::Result<()> {
    let (mut master, slave) = SerialPort::pair()?;
    let path = fs::read_link(format!("/proc/self/fd/{}", slave.as_raw_fd()))?;
    let number = pts_number(&path)?;
    master.set_write_timeout(Duration::from_secs(30))?;
    let output = master.try_clone()?;
    let mut stdout = io::stdout();
    stdout.write_all(b"RUS1")?;
    stdout.write_all(&number.to_be_bytes())?;
    stdout.flush()?;
    std::thread::Builder::new()
        .name("serial-output".into())
        .spawn(move || {
            let mut buf = [0; 8192];
            loop {
                match output.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => {
                        if stdout
                            .write_all(&buf[..n])
                            .and_then(|_| stdout.flush())
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => continue,
                    Err(_) => return,
                }
            }
        })?;
    io::copy(&mut io::stdin().lock(), &mut master)?;
    drop(slave);
    Ok(())
}

fn pts_number(path: &Path) -> io::Result<u32> {
    path.to_str()
        .and_then(|s| s.strip_prefix("/dev/pts/"))
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)
}

struct Wire<'a> {
    channel: &'a Channel,
    active: &'a dyn Fn() -> bool,
    pending: io::Cursor<Vec<u8>>,
}

impl Wire<'_> {
    fn send(&self, bytes: &[u8]) -> io::Result<()> {
        if !self
            .channel
            .send_interruptibly(bytes, self.active, |_| {})?
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    }
    fn read(&mut self, out: &mut [u8], wait: Duration) -> io::Result<usize> {
        if !(self.active)() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if self.pending.position() == self.pending.get_ref().len() as u64 {
            match self.channel.recv_timeout(wait) {
                Ok(Some(ChannelEvent::Data(data))) => self.pending = io::Cursor::new(data),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => return Ok(0),
                _ => return Err(io::ErrorKind::UnexpectedEof.into()),
            }
        }
        self.pending.read(out)
    }
    fn exact(&mut self, mut bytes: &mut [u8], startup: bool) -> io::Result<()> {
        let end = Instant::now() + Duration::from_secs(30);
        while !bytes.is_empty() {
            if startup && Instant::now() >= end {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let count = self.read(bytes, Duration::from_millis(100))?;
            bytes = &mut bytes[count..];
        }
        Ok(())
    }
}

fn serial(
    port: &Path,
    baud: u32,
    wire: &mut Wire<'_>,
    valid: impl FnOnce() -> bool,
    ready: impl FnOnce(String),
) -> io::Result<()> {
    let mut greeting = [0; 8];
    wire.exact(&mut greeting, true)?;
    if &greeting[..4] != b"RUS1" || !valid() {
        return Err(invalid());
    }
    let number = u32::from_be_bytes(greeting[4..].try_into().unwrap());
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(port)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_char_device() {
        return Err(invalid());
    }
    if port.parent() == Some(Path::new("/dev")) {
        let dev = fs::read_to_string(
            Path::new("/sys/class/tty")
                .join(port.file_name().ok_or_else(invalid)?)
                .join("dev"),
        )?;
        if dev.trim() != format!("{}:{}", libc::major(meta.rdev()), libc::minor(meta.rdev())) {
            return Err(invalid());
        }
    }
    file.try_lock()?;
    let mut port = SerialPort::from(OwnedFd::from(file));
    let old = port.get_configuration()?;
    let mut settings = old.clone();
    settings.set_raw();
    settings.set_char_size(serial2::CharSize::Bits8);
    settings.set_stop_bits(serial2::StopBits::One);
    settings.set_parity(serial2::Parity::None);
    settings.set_flow_control(serial2::FlowControl::None);
    settings.set_baud_rate(baud)?;
    port.set_read_timeout(Duration::from_millis(5))?;
    port.set_write_timeout(Duration::from_secs(2))?;
    port.set_configuration(&settings)?;
    ready(format!("/dev/pts/{number}"));
    let result = (|| loop {
        let mut bytes = [0; 8192];
        let n = wire.read(&mut bytes, Duration::from_millis(5))?;
        if n > 0 {
            port.write_all(&bytes[..n])?;
        }
        match port.read(&mut bytes) {
            Ok(0) => break Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => wire.send(&bytes[..n])?,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => (),
            Err(e) => break Err(e),
        }
    })();
    port.set_configuration(&old)?;
    result
}

struct Tree {
    root: File,
    entries: Vec<(PathBuf, u64, u64)>,
    manifest: Vec<u8>,
}

fn safe_open(root: &File, path: &Path, flags: rustix::fs::OFlags) -> io::Result<File> {
    use rustix::fs::*;
    Ok(openat2(
        root,
        path,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?
    .into())
}

impl Tree {
    fn scan(path: &Path, dev: u64, active: &dyn Fn() -> bool) -> io::Result<Self> {
        use rustix::fs::OFlags;
        let root = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(path)?;
        if root.metadata()?.dev() != dev {
            return Err(invalid());
        }
        let mut nodes = vec![serde_json::json!({"name":"USB","dir":true,"size":0,"parent":1})];
        let mut entries = vec![(PathBuf::new(), 0, 0)];
        let mut queue = vec![(root.try_clone()?, PathBuf::new(), 1)];
        while let Some((directory, parent, id)) = queue.pop() {
            for entry in fs::read_dir(format!("/proc/self/fd/{}", directory.as_raw_fd()))? {
                if !active() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name.starts_with('.')
                    || name.chars().any(char::is_control)
                    || name.contains([':', '\\'])
                    || name.ends_with(['.', ' '])
                {
                    continue;
                }
                let relative = parent.join(&name);
                let handle = match safe_open(&root, &relative, OFlags::PATH) {
                    Ok(file) => file,
                    Err(e)
                        if matches!(
                            e.raw_os_error(),
                            Some(libc::ELOOP | libc::EXDEV | libc::ENOENT | libc::EACCES)
                        ) =>
                    {
                        continue
                    }
                    Err(e) => return Err(e),
                };
                let meta = handle.metadata()?;
                if !meta.is_dir() && !meta.is_file() {
                    continue;
                }
                if nodes.len() >= 8192 || relative.components().count() > 64 {
                    return Err(invalid());
                }
                let size = if meta.is_dir() { 0 } else { meta.len() };
                nodes.push(
                    serde_json::json!({"parent":id,"dir":meta.is_dir(),"size":size,"name":name}),
                );
                if meta.is_dir() {
                    queue.push((
                        safe_open(&root, &relative, OFlags::RDONLY | OFlags::DIRECTORY)?,
                        relative.clone(),
                        nodes.len(),
                    ));
                }
                entries.push((relative, meta.ino(), size));
            }
        }
        let mut manifest = serde_json::to_vec(&nodes)?;
        if manifest.len() >= 1024 * 1024 {
            return Err(invalid());
        }
        manifest.push(b'\n');
        Ok(Self {
            root,
            entries,
            manifest,
        })
    }

    fn read(&self, packet: [u8; 16]) -> io::Result<Vec<u8>> {
        let id = u32::from_be_bytes(packet[..4].try_into().unwrap()) as usize;
        let off = u64::from_be_bytes(packet[4..12].try_into().unwrap());
        let len = u32::from_be_bytes(packet[12..].try_into().unwrap());
        let (path, inode, size) = self.entries.get(id.wrapping_sub(1)).ok_or_else(invalid)?;
        if len == 0
            || len > 1024 * 1024
            || off.checked_add(len.into()).is_none_or(|end| end > *size)
        {
            return Err(invalid());
        }
        let handle = safe_open(&self.root, path, rustix::fs::OFlags::PATH)?;
        let meta = handle.metadata()?;
        if !meta.is_file() || meta.ino() != *inode || meta.len() != *size {
            return Err(invalid());
        }
        let file = File::open(format!("/proc/self/fd/{}", handle.as_raw_fd()))?;
        let mut buf = vec![0; len as usize + 4];
        buf[..4].copy_from_slice(&len.to_be_bytes());
        file.read_exact_at(&mut buf[4..], off)?;
        Ok(buf)
    }
}

fn files(
    path: &Path,
    dev: u64,
    wire: &mut Wire<'_>,
    valid: impl FnOnce() -> bool,
    ready: impl FnOnce(String),
) -> io::Result<()> {
    let mut hello = [0; 4];
    wire.exact(&mut hello, true)?;
    if &hello != b"RUD1" || !valid() {
        return Err(invalid());
    }
    let tree = Tree::scan(path, dev, wire.active)?;
    wire.send(&tree.manifest)?;
    wire.exact(&mut hello, true)?;
    if &hello != b"OPEN" {
        return Err(invalid());
    }
    ready("~/Robotou-USB".into());
    loop {
        let mut packet = [0; 16];
        wire.exact(&mut packet, false)?;
        match tree.read(packet) {
            Ok(data) => wire.send(&data)?,
            Err(_) => wire.send(&u32::MAX.to_be_bytes())?,
        }
    }
}

pub(crate) struct Mapping {
    target: ShareTarget,
    stop: Arc<AtomicBool>,
    ready: Receiver<String>,
    label: String,
    endpoint: Option<String>,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn same_device(device: &UsbDevice, source: &Source) -> bool {
    robotou_usb::platform_inventory()
        .inventory()
        .is_ok_and(|list| {
            list.iter()
                .any(|d| d.incarnation == device.incarnation && sources(d).contains(source))
        })
}

impl Mapping {
    fn start(target: ShareTarget, device: UsbDevice, source: Source) -> io::Result<Self> {
        let label = format!("{} → {}", source.label(), target.destination);
        let (tx, ready) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let host = target.clone();
        std::thread::Builder::new()
            .name("usb-share".into())
            .spawn(move || {
                let active = || !cancel.load(Ordering::Acquire) && host.current();
                if !active() || !same_device(&device, &source) {
                    return;
                }
                let Ok(process) = host.start(matches!(source, Source::Serial(..))) else {
                    return;
                };
                let mut wire = Wire {
                    channel: &process.channel,
                    active: &active,
                    pending: io::Cursor::default(),
                };
                let valid = || active() && same_device(&device, &source);
                let report = |path| {
                    let _ = tx.send(path);
                };
                match &source {
                    Source::Serial(port, baud) => {
                        let _ = serial(port, *baud, &mut wire, valid, report);
                    }
                    Source::Drive(path, dev) => {
                        let _ = files(path, *dev, &mut wire, valid, report);
                    }
                }
                let _ = process.channel.close();
            })?;
        Ok(Self {
            target,
            stop,
            ready,
            label,
            endpoint: None,
        })
    }
    fn message(&self) -> String {
        format!(
            "{} · {}",
            self.endpoint.as_deref().unwrap_or_else(|| tr("Connecting")),
            self.label
        )
    }
}

#[derive(Default)]
pub(super) struct Controls {
    pub(super) options: Vec<Source>,
    pub(super) confirming: Option<(Source, ShareTarget)>,
    pub(super) active: Option<String>,
    pub(super) note: Option<&'static str>,
}

impl Controls {
    pub(super) fn refresh(&mut self, dev: Option<&UsbDevice>) {
        self.confirming = None;
        self.options = dev.map(sources).unwrap_or_default();
    }
    pub(super) fn rows(&self) -> Vec<String> {
        if let Some((source, host)) = &self.confirming {
            return vec![
                tr("Cancel").into(),
                tr("Start sharing").into(),
                source.label(),
                format!("→ {}", host.destination),
                tr(match source {
                    Source::Serial(..) => "The remote host can read and write this serial port.",
                    Source::Drive(..) => "Share visible files read-only at ~/Robotou-USB.",
                })
                .into(),
            ];
        }
        if let Some(active) = &self.active {
            return vec![tr("Stop sharing").into(), active.clone()];
        }
        self.options.iter().map(Source::label).collect()
    }
}

impl Picker {
    pub(super) fn setup_sources(&mut self) {
        let device = if self.details {
            self.filtered().nth(self.selected).cloned()
        } else {
            None
        };
        self.share.refresh(device.as_ref());
    }
    pub(super) fn sharing_keys(
        &mut self,
        key: KeyEvent,
        connection: Option<&robotou_remote::Connection>,
        mapping: &mut Option<Mapping>,
    ) -> bool {
        if key.kind != KeyEventKind::Press || !key.modifiers.is_empty() {
            return false;
        }
        if self.share.confirming.is_some() {
            match key.code {
                KeyCode::Esc => {
                    self.share.confirming = None;
                    self.detail_row = 0;
                }
                KeyCode::Enter => {
                    let (source, target) = self.share.confirming.take().unwrap();
                    let start = self.detail_row == 1;
                    self.detail_row = 0;
                    if start && mapping.is_none() && target.matches(connection) {
                        if let Some(d) = self.filtered().nth(self.selected).cloned() {
                            *mapping = Mapping::start(target, d, source).ok();
                        }
                        self.share.active = mapping.as_ref().map(Mapping::message);
                        if mapping.is_none() {
                            self.share.note = Some(tr("Cannot start USB sharing."));
                        }
                    } else if start {
                        self.share.note = Some(tr("Reconnect and refresh the USB list."));
                    }
                }
                KeyCode::Up | KeyCode::Down | KeyCode::Tab => {
                    self.detail_row = 1 - self.detail_row.min(1)
                }
                _ => (),
            }
            return true;
        }
        if self.share.active.is_some() {
            if matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Tab) {
                self.detail_row = 1 - self.detail_row.min(1);
            }
            if key.code == KeyCode::Enter && self.cursor() == 0 {
                *mapping = None;
                self.share.active = None;
                self.share.note = Some(tr("USB sharing stopped."));
                self.detail_row = 0;
                self.selected = 0;
                self.details = false;
                return true;
            }
            return key.code != KeyCode::Esc;
        }
        if key.code == KeyCode::Enter && self.details {
            if let Some(source) = self.share.options.get(self.detail_row).cloned() {
                if let Some(target) = connection.and_then(|c| self.probe.share_target(c)) {
                    self.share.confirming = Some((source, target));
                    self.detail_row = 0;
                    self.share.note = None;
                } else {
                    self.share.note =
                        Some(tr("Connect to a Linux SSH workspace and refresh with F5."));
                }
                return true;
            }
        }
        false
    }
}

impl App {
    pub(crate) fn poll_usb_share(&mut self) -> bool {
        let Some(mapping) = &mut self.usb_share else {
            return false;
        };
        let note = if !mapping.target.matches(self.remote.connection.as_ref()) || self.desk.parked {
            tr("USB sharing stopped.")
        } else {
            match mapping.ready.try_recv() {
                Ok(endpoint) => {
                    mapping.endpoint = Some(endpoint);
                    if let Mode::Usb(p) = &mut self.mode {
                        p.share.active = Some(mapping.message());
                    }
                    let message = mapping.message();
                    self.notify(message);
                    return true;
                }
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) if mapping.endpoint.is_some() => {
                    tr("USB sharing stopped.")
                }
                Err(TryRecvError::Disconnected) => {
                    tr("Cannot share. Check the device, permissions and remote robotou version.")
                }
            }
        };
        self.usb_share = None;
        if let Mode::Usb(p) = &mut self.mode {
            p.share.active = None;
            p.share.note = Some(note);
            p.details = false;
        }
        self.notify(note);
        true
    }
    pub(crate) fn usb_picker(&self) -> Picker {
        let mut state = Picker::open(self.remote.connection.as_ref());
        state.share.active = self.usb_share.as_ref().map(Mapping::message);
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_exposes_only_visible_regular_files_and_rechecks_identity() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("hello");
        fs::write(&file, b"abcdef").unwrap();
        fs::write(root.join(".private"), b"hidden").unwrap();
        symlink(root.join(".private"), root.join("redirect")).unwrap();
        let dev = root.metadata().unwrap().dev();
        let tree = Tree::scan(root, dev, &|| true).unwrap();
        assert_eq!(tree.entries.len(), 2);
        let mut packet = [0; 16];
        packet[3] = 2;
        packet[11] = 1;
        packet[15] = 3;
        assert_eq!(tree.read(packet).unwrap(), b"\0\0\0\x03bcd");
        fs::rename(&file, root.join(".old")).unwrap();
        symlink(root.join(".private"), &file).unwrap();
        assert!(tree.read(packet).is_err());
        fs::remove_file(&file).unwrap();
        fs::write(&file, b"123456").unwrap();
        assert!(tree.read(packet).is_err());
        packet[3] = 0;
        assert!(tree.read(packet).is_err());
        assert!(Tree::scan(root, dev, &|| false).is_err());
    }

    #[test]
    fn serial_framing_and_bidirectional_transfer_end_on_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let place = robotou_server::Place::at(dir.path().join("run"));
        let at = place.clone();
        let (tx, rx) = mpsc::channel();
        let daemon = std::thread::spawn(move || {
            robotou_server::daemon::serve(&at, Duration::from_secs(15), move || {
                let _ = tx.send(());
            })
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let client = robotou_server::Client::connect(&place).unwrap();
        let process = client
            .spawn(&["/bin/cat".into()], "/", &Default::default())
            .unwrap();
        let (mut peer, slave) = SerialPort::pair().unwrap();
        peer.set_read_timeout(Duration::from_secs(3)).unwrap();
        let path = fs::read_link(format!("/proc/self/fd/{}", slave.as_raw_fd())).unwrap();
        let n = pts_number(&path).unwrap();
        let mut header = b"RUS1".to_vec();
        header.extend(n.to_be_bytes());
        process.channel.send(&header).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let active = || !cancel.load(Ordering::Acquire);
            let mut wire = Wire {
                channel: &process.channel,
                active: &active,
                pending: io::Cursor::default(),
            };
            let result = serial(&path, 115200, &mut wire, || true, |s| tx.send(s).unwrap());
            let _ = process.channel.close();
            result
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(4)).unwrap(),
            format!("/dev/pts/{n}")
        );
        peer.write_all(b"hello\0\xff").unwrap();
        let mut bytes = [0; 7];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"hello\0\xff");
        stop.store(true, Ordering::Release);
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        client.stop().unwrap();
        assert!(daemon.join().unwrap().is_ok());
    }
}

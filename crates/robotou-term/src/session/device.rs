//! Direct client-side terminal connections. They never start a shell or a remote helper.
use super::{Size, TermSession};
use robotou_core::{i18n::tr, t};
use serial2::SerialPort;
use std::{
    io::{self, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
mod telnet;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Endpoint {
    Telnet {
        host: String,
        port: u16,
    },
    Serial {
        device: String,
        baud: u32,
        bits: u8,
        parity: String,
        stop: u8,
        flow: String,
    },
}

pub fn ports() -> io::Result<Vec<String>> {
    let mut ports: Vec<_> = SerialPort::available_ports()?
        .into_iter()
        .filter_map(|p| p.into_os_string().into_string().ok())
        .collect();
    ports.sort();
    Ok(ports)
}

pub fn valid_device(name: &str) -> bool {
    if name.is_empty() || name.len() > 512 || name.chars().any(char::is_control) {
        return false;
    }
    #[cfg(windows)]
    {
        name.get(..3).is_some_and(|v| v.eq_ignore_ascii_case("COM"))
            && name[3..].bytes().all(|b| b.is_ascii_digit())
            && name[3..].parse::<u16>().is_ok_and(|n| n > 0)
    }
    #[cfg(not(windows))]
    {
        let path = Path::new(name);
        path.starts_with("/dev")
            && path.file_name().is_some()
            && !path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
    }
}

impl Endpoint {
    pub fn valid(&self) -> bool {
        match self {
            Self::Telnet { host, port } => {
                *port != 0
                    && host.len() <= 253
                    && !host.is_empty()
                    && (host.parse::<std::net::IpAddr>().is_ok()
                        || host
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
                            && host.bytes().any(|b| b.is_ascii_alphanumeric()))
            }
            Self::Serial {
                device,
                baud,
                bits,
                parity,
                stop,
                flow,
            } => {
                valid_device(device)
                    && *baud > 0
                    && (5..=8).contains(bits)
                    && matches!(stop, 1 | 2)
                    && parity.parse::<serial2::Parity>().is_ok()
                    && flow.parse::<serial2::FlowControl>().is_ok()
            }
        }
    }

    pub fn description(&self) -> String {
        match self {
            Self::Telnet { host, port } if host.contains(':') => format!("Telnet [{host}]:{port}"),
            Self::Telnet { host, port } => format!("Telnet {host}:{port}"),
            Self::Serial {
                device,
                baud,
                bits,
                parity,
                stop,
                flow,
            } => format!(
                "{} {device} · {baud} {bits}{}{stop} · {flow}",
                tr("Serial"),
                parity.chars().next().unwrap_or('?').to_ascii_uppercase()
            ),
        }
    }

    fn open(&self, closed: &AtomicBool) -> io::Result<Wire> {
        let read = Duration::from_millis(20);
        let write = Duration::from_secs(3);
        match self {
            Self::Telnet { host, port } => {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut error = io::ErrorKind::AddrNotAvailable.into();
                for addr in (host.as_str(), *port).to_socket_addrs()? {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() || closed.load(Ordering::Acquire) {
                        break;
                    }
                    match TcpStream::connect_timeout(&addr, left.min(Duration::from_secs(4))) {
                        Ok(stream) => {
                            stream.set_read_timeout(Some(read))?;
                            stream.set_write_timeout(Some(write))?;
                            stream.set_nodelay(true)?;
                            return Ok(Wire::Telnet(stream, telnet::Codec::default()));
                        }
                        Err(e) => error = e,
                    }
                }
                Err(error)
            }
            Self::Serial {
                device,
                baud,
                bits,
                parity,
                stop,
                flow,
            } => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::FileTypeExt;
                    let path = std::fs::canonicalize(device)?;
                    if !path.starts_with("/dev") || !path.metadata()?.file_type().is_char_device() {
                        return Err(io::ErrorKind::InvalidInput.into());
                    }
                }
                let invalid = |_| io::Error::from(io::ErrorKind::InvalidInput);
                let mut port = SerialPort::open(device, |mut s: serial2::Settings| {
                    s.set_raw();
                    s.set_baud_rate(*baud)?;
                    s.set_char_size(
                        (*bits)
                            .try_into()
                            .map_err(|_| io::ErrorKind::InvalidInput)?,
                    );
                    s.set_stop_bits(
                        (*stop)
                            .try_into()
                            .map_err(|_| io::ErrorKind::InvalidInput)?,
                    );
                    s.set_parity(parity.parse().map_err(invalid)?);
                    s.set_flow_control(flow.parse().map_err(invalid)?);
                    Ok(s)
                })?;
                port.set_read_timeout(read)?;
                port.set_write_timeout(write)?;
                Ok(Wire::Serial(port))
            }
        }
    }
}

enum Wire {
    Telnet(TcpStream, telnet::Codec),
    Serial(SerialPort),
}

impl Wire {
    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Telnet(stream, _) => stream.write_all(&telnet::encode(bytes)),
            Self::Serial(port) => port.write_all(bytes),
        }
    }
    fn receive(&mut self, buf: &mut [u8], size: Size, text: &mut Vec<u8>) -> io::Result<bool> {
        match self {
            Self::Telnet(stream, codec) => {
                let n = stream.read(buf)?;
                let mut reply = Vec::new();
                codec.read(&buf[..n], size, text, &mut reply);
                stream.write_all(&reply)?;
                Ok(n != 0)
            }
            Self::Serial(port) => {
                let n = port.read(buf)?;
                text.extend_from_slice(&buf[..n]);
                Ok(n != 0)
            }
        }
    }
}

struct Shared {
    closed: AtomicBool,
    ready: AtomicBool,
    pending: AtomicUsize,
    size: Mutex<Size>,
}

pub(super) struct Link {
    pub(super) endpoint: Endpoint,
    input: SyncSender<Vec<u8>>,
    shared: Arc<Shared>,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
    }
}

impl Link {
    pub(super) fn resize(&self, size: Size) {
        *self.shared.size.lock().unwrap() = size;
    }
    pub(super) fn send(&self, bytes: &[u8]) -> Result<(), String> {
        if !self.shared.ready.load(Ordering::Acquire) {
            return Err(t!("Connection is not open."));
        }
        let full = || t!("Terminal input queue full. Nothing sent.");
        self.shared
            .pending
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(bytes.len())
                    .filter(|v| *v <= super::HOST_INPUT_LIMIT)
            })
            .map_err(|_| full())?;
        self.input.try_send(bytes.to_vec()).map_err(|_| {
            self.shared
                .pending
                .fetch_sub(bytes.len(), Ordering::Relaxed);
            full()
        })
    }
}

impl TermSession {
    pub fn endpoint(&self) -> Option<&Endpoint> {
        self.device.as_ref().map(|d| &d.endpoint)
    }

    pub(crate) fn connect_device(
        name: &str,
        root: &Path,
        size: Size,
        endpoint: Endpoint,
    ) -> Result<Self, String> {
        if !endpoint.valid() {
            return Err(t!("Invalid terminal connection settings."));
        }
        let mut term = Self::detached(name, root, size);
        let (input, rx) = mpsc::sync_channel::<Vec<u8>>(512);
        let shared = Arc::new(Shared {
            closed: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            pending: AtomicUsize::new(0),
            size: Mutex::new(term.size),
        });
        term.device = Some(Link {
            endpoint: endpoint.clone(),
            input,
            shared: shared.clone(),
        });
        let parser = term.parser.clone();
        let sync = term.sync.clone();
        let dirty = term.dirty.clone();
        let exited = term.exited.clone();
        term.note(&format!("[{}]\r\n", endpoint.description()));
        if matches!(endpoint, Endpoint::Telnet { .. }) {
            term.note(&format!(
                "[{}]\r\n",
                tr("Telnet is unencrypted. Use only on trusted networks.")
            ));
        }
        std::thread::Builder::new()
            .name("device-terminal".into())
            .spawn(move || {
                let run = || -> io::Result<()> {
                    let mut wire = endpoint.open(&shared.closed)?;
                    if shared.closed.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    super::lock(&parser).process(format!("[{}]\r\n", tr("Connected")).as_bytes());
                    dirty.store(true, Ordering::Release);
                    shared.ready.store(true, Ordering::Release);
                    let mut size = *shared.size.lock().unwrap();
                    let mut buf = [0; 8192];
                    let mut text = Vec::new();
                    while !shared.closed.load(Ordering::Acquire) {
                        let current = *shared.size.lock().unwrap();
                        if current != size {
                            size = current;
                            if let Wire::Telnet(stream, codec) = &mut wire {
                                let mut out = Vec::new();
                                codec.resize(size, &mut out);
                                stream.write_all(&out)?;
                            }
                        }
                        for bytes in rx.try_iter().take(64) {
                            if shared.closed.load(Ordering::Acquire) {
                                return Ok(());
                            }
                            wire.send(&bytes)?;
                            shared.pending.fetch_sub(bytes.len(), Ordering::Relaxed);
                        }
                        text.clear();
                        match wire.receive(&mut buf, size, &mut text) {
                            Ok(false) => break,
                            Ok(true) => (),
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    io::ErrorKind::WouldBlock
                                        | io::ErrorKind::TimedOut
                                        | io::ErrorKind::Interrupted
                                ) =>
                            {
                                continue
                            }
                            Err(e) => return Err(e),
                        }
                        if !text.is_empty() {
                            let (changed, answers) =
                                super::process_output(&parser, &sync, &text, Instant::now());
                            if changed {
                                dirty.store(true, Ordering::Release);
                            }
                            if !answers.is_empty() {
                                wire.send(&answers)?;
                            }
                        }
                    }
                    Ok(())
                };
                let result = run();
                shared.ready.store(false, Ordering::Release);
                let message = match result {
                    Ok(()) => tr("Disconnected").to_string(),
                    Err(err) => t!("Terminal connection failed: {err}", err = err.to_string()),
                };
                let mut sync = super::sync_lock(&sync);
                let mut parser = super::lock(&parser);
                super::finish_output_locked(&mut sync, &mut parser);
                parser.process(format!("\r\n[{message}]\r\n").as_bytes());
                exited.store(true, Ordering::Release);
                dirty.store(true, Ordering::Release);
            })
            .map_err(|e| e.to_string())?;
        Ok(term)
    }
}

//! Single-device Linux USB/IP export transport. Preparing a socket is
//! unprivileged. It neither changes a driver nor establishes kernel ownership.
//! Wire layout: https://docs.kernel.org/usb/usbip_protocol.html
use super::{sysfs::PinnedDevice, ConnectedSocketMetadata, LinuxSysfs};
use crate::{
    DeviceIncarnation, HelperFrame, LeaseHandle, UsbError, UsbErrorKind, LOOPBACK_ANY_PORT,
    MAX_DATA_FRAME,
};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

const IMPORT_LEN: usize = 40;
const REPLY_LEN: usize = 320;
const REQUEST_HEADER: [u8; 8] = [1, 0x11, 0x80, 3, 0, 0, 0, 0];
const REPLY_HEADER: [u8; 8] = [1, 0x11, 0, 3, 0, 0, 0, 0];

fn handshake() -> UsbError {
    UsbError::new(
        UsbErrorKind::Handshake,
        "invalid USB/IP import for this lease",
    )
}
fn socket_error(_: io::Error) -> UsbError {
    UsbError::new(UsbErrorKind::Endpoint, "USB loopback transport unavailable")
}

#[derive(PartialEq, Eq)]
pub(super) struct Attributes {
    pub speed: u32,
    pub subclass: u8,
    pub protocol: u8,
    pub configuration: u8,
    pub interfaces: u8,
}

struct LoopbackTcpPair {
    kernel: TcpStream,
    relay: TcpStream,
    metadata: ConnectedSocketMetadata,
}

fn make_connected_pair() -> io::Result<LoopbackTcpPair> {
    let listener = TcpListener::bind(LOOPBACK_ANY_PORT)?;
    let address = listener.local_addr()?;
    if !matches!(address,SocketAddr::V4(addr) if addr.ip()==LOOPBACK_ANY_PORT.ip() && addr.port()!=0)
    {
        return Err(io::ErrorKind::AddrNotAvailable.into());
    }
    let relay = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
    accept_own_peer(listener, relay)
}

fn accept_own_peer(listener: TcpListener, relay: TcpStream) -> io::Result<LoopbackTcpPair> {
    let address = listener.local_addr()?;
    let peer = relay.local_addr()?;
    if !matches!(peer,SocketAddr::V4(addr) if addr.ip()==LOOPBACK_ANY_PORT.ip() && addr.port()!=0)
        || relay.peer_addr()? != address
        || peer == address
    {
        return Err(io::ErrorKind::AddrNotAvailable.into());
    }
    // Our TCP connect already completed. Never wait for an unrelated peer.
    listener.set_nonblocking(true)?;
    for _ in 0..32 {
        let (kernel, source) = listener.accept()?;
        if source != peer {
            continue;
        }
        if kernel.local_addr()? != address || kernel.peer_addr()? != peer {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        drop(listener);
        kernel.set_nonblocking(false)?;
        kernel.set_nodelay(true)?;
        relay.set_nodelay(true)?;
        relay.set_nonblocking(true)?;
        return Ok(LoopbackTcpPair {
            kernel,
            relay,
            metadata: ConnectedSocketMetadata {
                local_port: address.port(),
                peer_port: peer.port(),
            },
        });
    }
    Err(io::ErrorKind::ConnectionAborted.into())
}

fn reply(device: &DeviceIncarnation, attrs: &Attributes) -> Result<[u8; REPLY_LEN], UsbError> {
    let mut bytes = [0; REPLY_LEN];
    let path = format!("/sys/devices/{}", device.topology_path);
    let bus = device.busid.as_str().as_bytes();
    if path.len() >= 256
        || !path.is_ascii()
        || path.bytes().any(|b| b.is_ascii_control())
        || bus.len() >= 32
        || device.busnum == 0
        || !(1..=127).contains(&device.devnum)
    {
        return Err(UsbError::new(
            UsbErrorKind::Unsupported,
            "USB device does not fit the USB/IP layout",
        ));
    }
    bytes[..8].copy_from_slice(&REPLY_HEADER);
    bytes[8..8 + path.len()].copy_from_slice(path.as_bytes());
    bytes[264..264 + bus.len()].copy_from_slice(bus);
    bytes[296..300].copy_from_slice(&u32::from(device.busnum).to_be_bytes());
    bytes[300..304].copy_from_slice(&u32::from(device.devnum).to_be_bytes());
    bytes[304..308].copy_from_slice(&attrs.speed.to_be_bytes());
    bytes[308..310].copy_from_slice(&device.id.vendor.to_be_bytes());
    bytes[310..312].copy_from_slice(&device.id.product.to_be_bytes());
    bytes[312..314].copy_from_slice(&device.descriptors.bcd_device.to_be_bytes());
    bytes[314..].copy_from_slice(&[
        device.descriptors.device_class,
        attrs.subclass,
        attrs.protocol,
        attrs.configuration,
        device.descriptors.configuration_count,
        attrs.interfaces,
    ]);
    Ok(bytes)
}

/// A pending, single-use negotiation. No listener remains when this is returned.
pub struct PreparedExport {
    sysfs: LinuxSysfs,
    pin: PinnedDevice,
    attributes: Attributes,
    pair: LoopbackTcpPair,
    lease: LeaseHandle,
    expected: [u8; IMPORT_LEN],
    received: usize,
}

impl PreparedExport {
    /// Must precede binding. The bridge is ready here without waiting for an importer.
    pub fn prepare(
        sysfs: &LinuxSysfs,
        device: &DeviceIncarnation,
        lease: LeaseHandle,
    ) -> Result<Self, UsbError> {
        let pin = sysfs.pin_device(&device.busid)?;
        if !device.reusable() || pin.incarnation != *device {
            return Err(UsbError::new(
                UsbErrorKind::IncarnationChanged,
                "USB device changed before export",
            ));
        }
        let attributes = sysfs.export_attributes(&pin)?;
        sysfs.check_export_source(&pin, &attributes)?;
        // Refuse an unrepresentable descriptor before reserving a kernel endpoint.
        reply(&pin.incarnation, &attributes)?;
        let mut expected = [0; IMPORT_LEN];
        expected[..8].copy_from_slice(&REQUEST_HEADER);
        expected[8..8 + device.busid.as_str().len()]
            .copy_from_slice(device.busid.as_str().as_bytes());
        let pair = make_connected_pair().map_err(socket_error)?;
        Ok(Self {
            sysfs: sysfs.clone(),
            pin,
            attributes,
            pair,
            lease,
            expected,
            received: 0,
        })
    }

    pub fn socket_metadata(&self) -> &ConnectedSocketMetadata {
        &self.pair.metadata
    }

    fn revalidate(&self) -> Result<(), UsbError> {
        if self.sysfs.export_attributes(&self.pin)? != self.attributes {
            return Err(UsbError::new(
                UsbErrorKind::IncarnationChanged,
                "USB configuration changed during import",
            ));
        }
        Ok(())
    }

    /// Consume one fragment. Any error permanently closes both ends. The reply
    /// is emitted only once and must be delivered before a handoff can proceed.
    pub fn serve_import(
        mut self,
        frame: HelperFrame,
        send: impl FnOnce(HelperFrame) -> Result<(), UsbError>,
    ) -> Result<Negotiation, UsbError> {
        let HelperFrame::Data { lease, bytes } = frame else {
            return Err(handshake());
        };
        if lease != self.lease
            || bytes.is_empty()
            || !self.expected[self.received..].starts_with(&bytes)
        {
            return Err(handshake());
        }
        self.received += bytes.len();
        if self.received < IMPORT_LEN {
            return Ok(Negotiation::Pending(self));
        }
        self.revalidate()?;
        let bytes = reply(&self.pin.incarnation, &self.attributes)?.to_vec();
        send(HelperFrame::Data { lease, bytes })?;
        self.revalidate()?;
        Ok(Negotiation::Ready(NegotiatedExport(self)))
    }
}

pub enum Negotiation {
    Pending(PreparedExport),
    Ready(NegotiatedExport),
}

/// The transport accepted the device descriptor. A driver handoff and
/// verification still require the local guardian's journaled transaction.
pub struct NegotiatedExport(PreparedExport);

impl NegotiatedExport {
    /// The consumer owns the connected kernel endpoint. Neither a returned
    /// socket nor a successful negotiation is evidence of a driver change.
    pub fn into_endpoints(self) -> Result<(TcpStream, ExportPump), UsbError> {
        self.0.revalidate()?;
        let pair = self.0.pair;
        Ok((
            pair.kernel,
            ExportPump {
                stream: pair.relay,
                lease: self.0.lease,
                pending: Vec::new(),
                offset: 0,
                scratch: vec![0; MAX_DATA_FRAME],
            },
        ))
    }
}

/// A nonblocking relay. At most one inbound frame is retained. The owner
/// confirms channel credit only after flush returns true.
pub struct ExportPump {
    stream: TcpStream,
    lease: LeaseHandle,
    pending: Vec<u8>,
    offset: usize,
    scratch: Vec<u8>,
}

impl ExportPump {
    pub fn queue(&mut self, frame: HelperFrame) -> Result<(), UsbError> {
        let HelperFrame::Data { lease, bytes } = frame else {
            return Err(handshake());
        };
        if !self.pending.is_empty()
            || lease != self.lease
            || bytes.is_empty()
            || bytes.len() > MAX_DATA_FRAME
        {
            return Err(handshake());
        }
        self.pending = bytes;
        self.offset = 0;
        Ok(())
    }

    pub fn flush(&mut self) -> Result<bool, UsbError> {
        if self.pending.is_empty() {
            return Ok(true);
        }
        match self.stream.write(&self.pending[self.offset..]) {
            Ok(0) => return Err(ended()),
            Ok(n) => self.offset += n,
            Err(e) if retry(&e) => return Ok(false),
            Err(_) => return Err(ended()),
        }
        if self.offset == self.pending.len() {
            self.pending.clear();
            self.offset = 0;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn receive(&mut self) -> Result<Option<HelperFrame>, UsbError> {
        match self.stream.read(&mut self.scratch) {
            Ok(0) => Err(ended()),
            Ok(n) => Ok(Some(HelperFrame::Data {
                lease: self.lease,
                bytes: self.scratch[..n].to_vec(),
            })),
            Err(e) if retry(&e) => Ok(None),
            Err(_) => Err(ended()),
        }
    }
}

fn retry(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}
fn ended() -> UsbError {
    UsbError::new(UsbErrorKind::ConnectionLost, "USB loopback stream closed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_accepts_only_its_own_peer_and_leaves_no_listener() {
        use std::{fs, os::fd::AsRawFd};
        let listener = TcpListener::bind(LOOPBACK_ANY_PORT).unwrap();
        let socket = fs::read_link(format!("/proc/self/fd/{}", listener.as_raw_fd())).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut other = TcpStream::connect(addr).unwrap();
        other
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let relay = TcpStream::connect(addr).unwrap();
        let own = relay.local_addr().unwrap();
        let pair = accept_own_peer(listener, relay).unwrap();
        assert_eq!(pair.kernel.peer_addr().unwrap(), own);
        assert_eq!(pair.relay.peer_addr().unwrap(), addr);
        assert_eq!(pair.metadata.local_port, addr.port());
        assert_eq!(pair.metadata.peer_port, own.port());
        assert_eq!(other.read(&mut [0; 1]).unwrap(), 0);
        // A parallel test can reuse the port as soon as our listener closes.
        // Check the original socket, including any duplicate descriptors.
        for entry in fs::read_dir("/proc/self/fd").unwrap() {
            match fs::read_link(entry.unwrap().path()) {
                Ok(target) => assert!(target != socket, "USB listener is still open"),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => panic!("cannot inspect test descriptor: {e}"),
            }
        }
        // Concurrent process tests may briefly inherit the socket until exec.
        // Also verify that a new connection is refused once those copies close.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            match TcpStream::connect_timeout(&addr, Duration::from_millis(100)) {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => break,
                result => assert!(
                    std::time::Instant::now() < deadline,
                    "expected USB listener to reject new connections: {result:?}"
                ),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

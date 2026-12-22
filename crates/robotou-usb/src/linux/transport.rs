//! Both USB/IP endpoints use a private TCP pair and a bounded framed relay.
use super::ConnectedSocketMetadata;
use crate::{HelperFrame, LeaseHandle, UsbError, UsbErrorKind, LOOPBACK_ANY_PORT, MAX_DATA_FRAME};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

pub(super) fn handshake() -> UsbError {
    UsbError::new(
        UsbErrorKind::Handshake,
        "invalid USB/IP import for this lease",
    )
}
fn socket_error(_: io::Error) -> UsbError {
    UsbError::new(UsbErrorKind::Endpoint, "USB loopback transport unavailable")
}

pub(super) struct LoopbackTcpPair {
    kernel: TcpStream,
    relay: TcpStream,
    pub(super) metadata: ConnectedSocketMetadata,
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

impl LoopbackTcpPair {
    pub(super) fn open() -> Result<Self, UsbError> {
        make_connected_pair().map_err(socket_error)
    }

    pub(super) fn split(self, lease: LeaseHandle) -> (TcpStream, UsbPump) {
        (
            self.kernel,
            UsbPump {
                stream: self.relay,
                closed: false,
                lease,
                pending: Vec::new(),
                offset: 0,
                scratch: vec![0; MAX_DATA_FRAME],
            },
        )
    }
}

/// A nonblocking relay. At most one inbound frame is retained. The owner
/// confirms channel credit only after flush returns true.
pub struct UsbPump {
    stream: TcpStream,
    closed: bool,
    lease: LeaseHandle,
    pending: Vec<u8>,
    offset: usize,
    scratch: Vec<u8>,
}

impl UsbPump {
    pub fn lease(&self) -> LeaseHandle {
        self.lease
    }

    /// Wake the endpoint even if its owner still holds this relay while cleaning up.
    pub fn shutdown(&mut self) {
        self.closed = true;
        self.pending.clear();
        self.offset = 0;
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    pub fn queue(&mut self, frame: HelperFrame) -> Result<(), UsbError> {
        if self.closed {
            return Err(ended());
        }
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
        if self.closed {
            return Err(ended());
        }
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
        if self.closed {
            return Err(ended());
        }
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
    }
}

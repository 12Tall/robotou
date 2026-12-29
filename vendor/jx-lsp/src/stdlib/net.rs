//! VM network handles. The same nonblocking operations serve synchronous
//! scripts and cooperative tasks. Only the owner of the event loop waits.
mod web;

use super::Builtin;
use crate::lexer::{Pos, Result as VmResult};
use crate::value::{ArrayConstraintUndo, Type, Value};
use std::cell::{Cell, RefCell};
use std::io::{self, Error, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::rc::Rc;
use std::time::{Duration, Instant};

const LIMIT: usize = 65536;
const MAX_OPEN: usize = 256;
thread_local! {static OPEN: Cell<usize> = const {Cell::new(0)};}

macro_rules! registry {
    ($($op:ident => $name:literal ($($arg:ident),*) -> $result:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Op { $($op),+ }
        pub(super) const EXPORTS: &[Builtin] = &[$(Builtin::Net(Op::$op)),+];
        impl Op {
            pub(super) fn name(self) -> &'static str {
                match self {$(Self::$op => $name),+}
            }
            pub(super) fn signature(self) -> (&'static [Type], Type) {
                match self {$(Self::$op => (&[$(Type::$arg),*], Type::$result)),+}
            }
        }
    };
}
registry! {
    Resolve => "resolve"(String) -> Dynamic,
    Listen => "tcpListen"(String,I32) -> Socket,
    Connect => "tcpConnect"(String,I32,I32) -> Dynamic,
    Accept => "tcpAccept"(Socket,I32) -> Dynamic,
    Send => "tcpSend"(Socket,Dynamic,I32) -> Dynamic,
    Receive => "tcpReceive"(Socket,I32,I32) -> Dynamic,
    Bind => "udpBind"(String,I32) -> Socket,
    SendTo => "udpSendTo"(Socket,String,I32,Dynamic,I32) -> Dynamic,
    ReceiveFrom => "udpReceive"(Socket,I32,I32) -> Dynamic,
    LocalPort => "localPort"(Socket) -> I32,
    PeerHost => "peerHost"(Socket) -> String,
    PeerPort => "peerPort"(Socket) -> I32,
    Shutdown => "tcpShutdownWrite"(Socket) -> Bool,
    Close => "closeSocket"(Socket) -> Bool,
    Get => "httpGet"(String,I32,String,I32) -> Dynamic,
    Upgrade => "wsConnect"(String,I32,String,I32) -> Socket,
    SendText => "wsSendText"(Socket,String,I32) -> Bool,
    ReadText => "wsReadText"(Socket,I32) -> Dynamic,
    CloseWeb => "wsClose"(Socket,I32) -> Bool,
}

#[derive(Debug)]
enum Endpoint {
    Tcp(TcpStream),
    Listener(TcpListener),
    Udp(UdpSocket),
    Web(web::Connection),
}

#[derive(Debug)]
struct Owner(Option<Endpoint>);
impl Owner {
    fn close(&mut self) -> bool {
        if self.0.take().is_none() {
            return false;
        }
        OPEN.set(OPEN.get() - 1);
        true
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Clone, Debug)]
pub struct Socket(Rc<RefCell<Owner>>);
impl PartialEq for Socket {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}
impl Socket {
    fn new(endpoint: Endpoint) -> io::Result<Self> {
        if OPEN.get() >= MAX_OPEN {
            return Err(Error::other("socket limit exceeded (256)"));
        }
        OPEN.set(OPEN.get() + 1);
        Ok(Self(Rc::new(RefCell::new(Owner(Some(endpoint))))))
    }

    fn with<T>(&self, f: impl FnOnce(&Endpoint) -> io::Result<T>) -> io::Result<T> {
        let owner = self.0.borrow();
        f(owner
            .0
            .as_ref()
            .ok_or_else(|| Error::other("socket closed"))?)
    }
}

fn port(n: i32) -> io::Result<u16> {
    u16::try_from(n).map_err(|_| Error::other("port must be in 0..65535"))
}
fn address(ip: &str, n: i32) -> io::Result<SocketAddr> {
    Ok(SocketAddr::new(
        ip.parse()
            .map_err(|_| Error::other("expected numeric IP address"))?,
        port(n)?,
    ))
}
fn size(n: i32) -> io::Result<usize> {
    if !(1..=LIMIT as i32).contains(&n) {
        return Err(Error::other("receive limit must be in 1..65536"));
    }
    Ok(n as usize)
}
fn timeout(n: i32) -> io::Result<u32> {
    n.try_into()
        .map_err(|_| Error::other("expected nonnegative timeout in milliseconds"))
}
fn bytes(data: &[u8], undo: &ArrayConstraintUndo) -> Value {
    undo.array(data.iter().map(|&b| Value::Int(b.into())).collect())
}
fn object<const N: usize>(entries: [(&str, Value); N]) -> Value {
    let (keys, values) = entries.into_iter().map(|(k, v)| (k.to_owned(), v)).unzip();
    Value::object(keys, values)
}
fn wrong() -> Error {
    Error::other("invalid socket kind or arguments")
}

enum Action {
    Connect,
    Accept,
    Send(Vec<u8>),
    Receive(usize),
    SendTo(SocketAddr, Vec<u8>),
    ReceiveFrom(usize),
}

pub(crate) struct Transfer {
    socket: Socket,
    action: Action,
    op: Op,
    pub(crate) ms: u32,
}

impl Transfer {
    pub(crate) fn name(&self) -> &'static str {
        self.op.name()
    }

    pub(crate) fn interest(&self) -> io::Result<(i32, bool)> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let fd = self.socket.with(|s| {
                Ok(match s {
                    Endpoint::Tcp(s) => s.as_raw_fd(),
                    Endpoint::Web(_) => return Err(wrong()),
                    Endpoint::Listener(s) => s.as_raw_fd(),
                    Endpoint::Udp(s) => s.as_raw_fd(),
                })
            })?;
            Ok((
                fd,
                matches!(
                    self.action,
                    Action::Send(_) | Action::SendTo(..) | Action::Connect
                ),
            ))
        }
        #[cfg(not(unix))]
        Err(Error::other("network waits require Linux x86-64"))
    }

    pub(crate) fn attempt(&self, undo: &ArrayConstraintUndo) -> io::Result<Option<Value>> {
        let result = self.socket.with(|socket| match (socket, &self.action) {
            (Endpoint::Tcp(s), Action::Connect) => {
                if let Some(err) = s.take_error()? {
                    return Err(err);
                }
                match s.peer_addr() {
                    Ok(_) => Ok(Value::Socket(self.socket.clone())),
                    Err(e) if e.kind() == ErrorKind::NotConnected => {
                        Err(ErrorKind::WouldBlock.into())
                    }
                    Err(e) => Err(e),
                }
            }
            (Endpoint::Listener(l), Action::Accept) => {
                let (s, _) = l.accept()?;
                s.set_nonblocking(true)?;
                Ok(Value::Socket(Socket::new(Endpoint::Tcp(s))?))
            }
            (Endpoint::Tcp(s), Action::Send(buf)) => {
                let mut stream = s;
                let n = stream.write(buf)?;
                if n == 0 && !buf.is_empty() {
                    return Err(ErrorKind::WriteZero.into());
                }
                Ok(Value::Int(n as i32))
            }
            (Endpoint::Tcp(s), Action::Receive(limit)) => {
                let mut buf = vec![0; *limit];
                let mut stream = s;
                let n = stream.read(&mut buf)?;
                Ok(bytes(&buf[..n], undo))
            }
            (Endpoint::Udp(s), Action::SendTo(addr, data)) => {
                Ok(Value::Int(s.send_to(data, addr)? as i32))
            }
            (Endpoint::Udp(s), Action::ReceiveFrom(limit)) => {
                let mut buf = vec![0; limit + 1];
                let (n, from) = s.recv_from(&mut buf)?;
                if n > *limit {
                    return Err(Error::other("datagram exceeds receive limit"));
                }
                Ok(object([
                    ("host", Value::Text(from.ip().to_string().into())),
                    ("port", Value::Int(from.port().into())),
                    ("bytes", bytes(&buf[..n], undo)),
                ]))
            }
            _ => Err(wrong()),
        });
        match result {
            Ok(v) => Ok(Some(v)),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    fn run(&self, undo: &ArrayConstraintUndo) -> io::Result<Value> {
        let until = Instant::now() + Duration::from_millis(self.ms.into());
        loop {
            if self.ms > 0 && Instant::now() >= until {
                return Ok(Value::Null);
            }
            if let Some(v) = self.attempt(undo)? {
                return Ok(v);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(Value::Null);
            }
            #[cfg(all(
                target_os = "linux",
                target_arch = "x86_64",
                target_pointer_width = "64"
            ))]
            if let Err(e) = crate::host::stream::wait(
                [None, None],
                &[self.interest()?],
                left.as_nanos().div_ceil(1_000_000) as i32,
            ) && e.kind() != ErrorKind::Interrupted
            {
                return Err(e);
            }
            #[cfg(not(all(
                target_os = "linux",
                target_arch = "x86_64",
                target_pointer_width = "64"
            )))]
            return Err(Error::other("network waits require Linux x86-64"));
        }
    }
}

impl Op {
    fn start(self, args: &[Value]) -> io::Result<Option<Transfer>> {
        use Value::{Int, Socket as Handle, Text};
        let (socket, action, ms) = match (self, args) {
            (Self::Connect, [Text(host), Int(n), Int(ms)]) => {
                let addr = address(host, *n)?;
                let ms = timeout(*ms)?;
                #[cfg(all(
                    target_os = "linux",
                    target_arch = "x86_64",
                    target_pointer_width = "64"
                ))]
                {
                    let stream = crate::host::stream::connect(addr)?;
                    return Ok(Some(Transfer {
                        socket: Socket::new(Endpoint::Tcp(stream))?,
                        action: Action::Connect,
                        op: self,
                        ms,
                    }));
                }
                #[cfg(not(all(
                    target_os = "linux",
                    target_arch = "x86_64",
                    target_pointer_width = "64"
                )))]
                {
                    let _ = (addr, ms);
                    return Err(Error::other("network waits require Linux x86-64"));
                }
            }
            (Self::Accept, [Handle(s), Int(ms)]) => (s, Action::Accept, *ms),
            (Self::Send, [Handle(s), data, Int(ms)]) => {
                (s, Action::Send(data.network_bytes(LIMIT)?), *ms)
            }
            (Self::Receive, [Handle(s), Int(n), Int(ms)]) => (s, Action::Receive(size(*n)?), *ms),
            (Self::SendTo, [Handle(s), Text(host), Int(n), data, Int(ms)]) => (
                s,
                Action::SendTo(address(host, *n)?, data.network_bytes(65507)?),
                *ms,
            ),
            (Self::ReceiveFrom, [Handle(s), Int(n), Int(ms)]) => {
                (s, Action::ReceiveFrom(size(*n)?), *ms)
            }
            _ => return Ok(None),
        };
        Ok(Some(Transfer {
            socket: socket.clone(),
            action,
            op: self,
            ms: timeout(ms)?,
        }))
    }

    pub(crate) fn may_wait(self) -> bool {
        !matches!(
            self,
            Self::Listen
                | Self::Bind
                | Self::LocalPort
                | Self::PeerHost
                | Self::PeerPort
                | Self::Shutdown
                | Self::Close
        )
    }

    pub(crate) fn event(self, args: &[Value], pos: Pos) -> VmResult<Option<Transfer>> {
        if matches!(
            self,
            Self::Resolve
                | Self::Get
                | Self::Upgrade
                | Self::SendText
                | Self::ReadText
                | Self::CloseWeb
        ) {
            return Err(pos.error(format!("{} requires synchronous VM execution", self.name())));
        }
        self.start(args)
            .map_err(|e| pos.error(format!("{}: {e}", self.name())))
    }

    pub(super) fn call(
        self,
        args: &[Value],
        pos: Pos,
        undo: &ArrayConstraintUndo,
    ) -> VmResult<Value> {
        self.execute(args, undo)
            .map_err(|e| pos.error(format!("{}: {e}", self.name())))
    }

    fn execute(self, args: &[Value], undo: &ArrayConstraintUndo) -> io::Result<Value> {
        use Value::{Bool, Int, Socket as Handle, Text};
        if let Some(job) = self.start(args)? {
            return job.run(undo);
        }
        match (self, args) {
            (Self::Resolve, [Text(host)]) => {
                let mut ips = Vec::<IpAddr>::new();
                for a in (host.as_ref(), 0).to_socket_addrs()? {
                    if !ips.contains(&a.ip()) {
                        ips.push(a.ip());
                    }
                    if ips.len() >= 64 {
                        break;
                    }
                }
                Ok(undo.array(
                    ips.into_iter()
                        .map(|ip| Text(ip.to_string().into()))
                        .collect(),
                ))
            }
            (Self::Listen, [Text(host), Int(n)]) => {
                let s = TcpListener::bind(address(host, *n)?)?;
                s.set_nonblocking(true)?;
                Ok(Handle(Socket::new(Endpoint::Listener(s))?))
            }
            (Self::Bind, [Text(host), Int(n)]) => {
                let s = UdpSocket::bind(address(host, *n)?)?;
                s.set_nonblocking(true)?;
                Ok(Handle(Socket::new(Endpoint::Udp(s))?))
            }
            (Self::Close, [Handle(s)]) => Ok(Bool(s.0.borrow_mut().close())),
            (Self::LocalPort, [Handle(s)]) => s.with(|s| {
                let addr = match s {
                    Endpoint::Listener(s) => s.local_addr(),
                    Endpoint::Tcp(s) => s.local_addr(),
                    Endpoint::Web(s) => s.stream().local_addr(),
                    Endpoint::Udp(s) => s.local_addr(),
                }?;
                Ok(Int(addr.port().into()))
            }),
            (Self::PeerHost | Self::PeerPort, [Handle(s)]) => s.with(|s| {
                let s = match s {
                    Endpoint::Tcp(s) => s,
                    Endpoint::Web(w) => w.stream(),
                    _ => return Err(wrong()),
                };
                let addr = s.peer_addr()?;
                Ok(if self == Self::PeerPort {
                    Int(addr.port().into())
                } else {
                    Text(addr.ip().to_string().into())
                })
            }),
            (Self::Shutdown, [Handle(s)]) => s.with(|s| {
                let Endpoint::Tcp(stream) = s else {
                    return Err(wrong());
                };
                stream.shutdown(std::net::Shutdown::Write)?;
                Ok(Bool(true))
            }),
            _ => web::call(self, args),
        }
    }
}

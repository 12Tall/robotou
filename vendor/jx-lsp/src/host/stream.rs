//! Nonblocking byte streams for the cooperative VM. Never change status flags
//! on an open file description shared with the shell or another process.
use super::{file, syscall};
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

pub(crate) struct Stream {
    file: File,
    socket: bool,
}

impl Stream {
    pub(crate) fn open(output: bool) -> io::Result<Self> {
        let fd = if output {
            io::stdout().as_fd().try_clone_to_owned()?
        } else {
            io::stdin().as_fd().try_clone_to_owned()?
        };
        let file = File::from(fd);
        let number = file.as_raw_fd();
        let metadata = file.metadata()?;
        let kind = metadata.file_type();
        if kind.is_socket() {
            let mut ty = 0i32;
            let mut size = 4u32;
            // SAFETY: getsockopt(SOL_SOCKET, SO_TYPE) fills one i32 and its length.
            unsafe {
                syscall(
                    55,
                    [
                        number as usize,
                        1,
                        3,
                        &raw mut ty as usize,
                        &raw mut size as usize,
                        0,
                    ],
                )
            }?;
            if ty != 1 {
                return Err(io::Error::other("expected a stream socket"));
            }
            return Ok(Self { file, socket: true });
        }
        // O_NONBLOCK does not prevent disk I/O from blocking. Only reopen
        // pipes, terminals and /dev/null (Linux device 1:3).
        if !kind.is_fifo()
            && !(kind.is_char_device() && (metadata.rdev() == 0x103 || file.is_terminal()))
        {
            return Err(io::Error::other(
                "expected a pipe, stream socket, terminal or /dev/null",
            ));
        }
        // SAFETY: F_GETFL takes only the live descriptor and command.
        let mode = unsafe { syscall(72, [number as usize, 3, 0, 0, 0, 0]) }? & 3;
        if mode != 2 && mode != usize::from(output) {
            return Err(io::Error::other("wrong stream direction"));
        }
        let private = OpenOptions::new()
            .read(!output)
            .write(output)
            .custom_flags(0o4000 | 0o400) // O_NONBLOCK | O_NOCTTY
            .open(format!("/proc/self/fd/{number}"))?;
        Ok(Self {
            file: private,
            socket: false,
        })
    }

    pub(crate) fn transfer(&self, output: bool, byte: &mut u8) -> io::Result<usize> {
        let fd = self.file.as_raw_fd();
        if self.socket {
            // SAFETY: recvfrom/sendto on a connected stream borrow exactly
            // one byte. MSG_DONTWAIT is per call; MSG_NOSIGNAL is send-only.
            let (number, flags) = if output { (44, 0x4040) } else { (45, 0x40) };
            unsafe {
                syscall(
                    number,
                    [fd as usize, byte as *mut u8 as usize, 1, flags, 0, 0],
                )
            }
        } else if output {
            file::write(fd, std::slice::from_ref(byte))
        } else {
            file::read(fd, std::slice::from_mut(byte))
        }
    }
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

// Readiness is only a hint. The owner retries nonblocking operations and
// recomputes the remaining time even when a signal interrupted poll.
pub(crate) fn wait(
    streams: [Option<&Stream>; 2],
    sockets: &[(i32, bool)],
    millis: i32,
) -> io::Result<()> {
    let mut fds = Vec::with_capacity(2 + sockets.len());
    fds.extend((0..2).map(|i| PollFd {
        fd: streams[i].map_or(-1, |s| s.file.as_raw_fd()),
        events: if i == 0 { 1 } else { 4 }, // POLLIN, POLLOUT
        revents: 0,
    }));
    fds.extend(sockets.iter().map(|&(fd, write)| PollFd {
        fd,
        events: if write { 4 } else { 1 },
        revents: 0,
    }));
    poll(&mut fds, millis).map(drop)
}

pub(crate) fn stdin_ready(millis: i32) -> io::Result<bool> {
    let mut input = [PollFd {
        fd: 0,
        events: 1,
        revents: 0,
    }];
    poll(&mut input, millis).map(|n| n != 0)
}

fn poll(fds: &mut [PollFd], millis: i32) -> io::Result<usize> {
    // SAFETY: poll has exclusive access to all LP64 pollfd records.
    unsafe {
        syscall(
            7,
            [
                fds.as_mut_ptr() as usize,
                fds.len(),
                millis as usize,
                0,
                0,
                0,
            ],
        )
    }
}

// Linux socket creation is nonblocking from the first connect attempt.
// The stream owns the descriptor on every exit, including cancellation.
pub(crate) fn connect(address: std::net::SocketAddr) -> io::Result<std::net::TcpStream> {
    use std::net::{SocketAddr, TcpStream};
    use std::os::fd::FromRawFd;
    let mut raw = [0u8; 28];
    let (family, len) = match address {
        SocketAddr::V4(v4) => {
            raw[4..8].copy_from_slice(&v4.ip().octets());
            (2u16, 16)
        }
        SocketAddr::V6(v6) => {
            raw[8..24].copy_from_slice(&v6.ip().octets());
            raw[24..].copy_from_slice(&v6.scope_id().to_ne_bytes());
            (10u16, 28)
        }
    };
    raw[..2].copy_from_slice(&family.to_ne_bytes());
    raw[2..4].copy_from_slice(&address.port().to_be_bytes());
    // SAFETY: socket returns a fresh SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC fd.
    let fd = unsafe { syscall(41, [family as usize, 0o2004001, 0, 0, 0, 0]) }?;
    let stream = unsafe { TcpStream::from_raw_fd(fd as i32) };
    // SAFETY: connect copies len initialized sockaddr_in or sockaddr_in6 bytes.
    match unsafe { syscall(42, [fd, raw.as_ptr() as usize, len, 0, 0, 0]) } {
        Ok(_) => Ok(stream),
        Err(e) if e.raw_os_error() == Some(115) => Ok(stream), // EINPROGRESS
        Err(e) => Err(e),
    }
}

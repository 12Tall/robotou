//! The profile lock serializes stale socket recovery. Validate both peers
//! before using the existing typed workspace-open protocol.
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

pub(crate) type Stream = UnixStream;
pub(crate) struct Listener {
    socket: UnixListener,
    path: PathBuf,
    _lock: File,
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn verified(stream: Stream) -> io::Result<Stream> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: the socket remains open and both output pointers are valid.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: geteuid has no preconditions.
    if uid != unsafe { libc::geteuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(super::IO_TIMEOUT))?;
    stream.set_write_timeout(Some(super::IO_TIMEOUT))?;
    Ok(stream)
}

pub(crate) fn listen(dir: &Path, _: &str) -> io::Result<Listener> {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    let lock = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(".desktop.lock"))?;
    match lock.try_lock() {
        Ok(()) => (),
        Err(std::fs::TryLockError::WouldBlock) => return Err(io::ErrorKind::AddrInUse.into()),
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    let path = dir.join(".desktop.sock");
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_socket()) {
        fs::remove_file(&path)?;
    }
    let socket = UnixListener::bind(&path)?;
    socket.set_nonblocking(true)?;
    Ok(Listener {
        socket,
        path,
        _lock: lock,
    })
}

pub(crate) fn accept(listener: &Listener) -> io::Result<Stream> {
    verified(listener.socket.accept()?.0)
}

pub(crate) fn connect(dir: &Path, _: &str) -> io::Result<Stream> {
    let path = dir.join(".desktop.sock");
    for _ in 0..30 {
        match UnixStream::connect(&path) {
            Ok(stream) => return verified(stream),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

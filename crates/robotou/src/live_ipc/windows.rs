//! Local-only byte pipes. Keep a listening instance alive throughout the
//! handoff, so a second launcher cannot claim the owner's endpoint.
mod security;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::process::Child;
use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant};

use super::IO_TIMEOUT;
use sha2::{Digest, Sha256};
use windows_sys::Win32::{
    Foundation::{
        GetLastError, SetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_NO_DATA,
        ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING, INVALID_HANDLE_VALUE,
    },
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX, SECURITY_ANONYMOUS},
    System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PeekNamedPipe,
        SetNamedPipeHandleState, PIPE_NOWAIT, PIPE_REJECT_REMOTE_CLIENTS,
    },
    System::Threading::CreateMutexW,
};

const PIPE_CAPACITY: u32 = 64 * 1024;

fn address(dir: &Path, name: &str, account: &str) -> io::Result<String> {
    if !robotou_core::session::valid_session_name(name) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut hash = Sha256::new();
    hash.update(b"robotou-win-ipc-v1\0");
    hash.update(account);
    hash.update([0]);
    hash.update(dir.canonicalize()?.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(name.to_ascii_lowercase());
    Ok(format!(r"\\.\pipe\robotou-{:x}", hash.finalize()))
}

struct Endpoint {
    name: Vec<u16>,
    descriptor: security::Descriptor,
}

impl Endpoint {
    fn create(&self, first: bool) -> io::Result<File> {
        let flags = if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
        // SAFETY: name is NUL-terminated; the descriptor lives through this
        // synchronous call. The returned handle is non-inheritable and owned.
        let handle = unsafe {
            CreateNamedPipeW(
                self.name.as_ptr(),
                PIPE_ACCESS_DUPLEX | flags,
                PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                8,
                PIPE_CAPACITY,
                PIPE_CAPACITY,
                0,
                &self.descriptor.attributes(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let error = io::Error::last_os_error();
            return Err(
                if first
                    && (error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
                        || error.kind() == io::ErrorKind::AlreadyExists)
                {
                    io::ErrorKind::AddrInUse.into()
                } else {
                    error
                },
            );
        }
        // SAFETY: checked above; transfer ownership once.
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}

pub(crate) struct Listener {
    endpoint: Endpoint,
    waiting: RefCell<File>,
    _lease: OwnedHandle,
}

pub(crate) fn listen(dir: &Path, name: &str) -> io::Result<Listener> {
    let sid = security::account()?;
    let path = address(dir, name, &sid)?;
    let endpoint = Endpoint {
        name: path.encode_utf16().chain([0]).collect(),
        descriptor: security::Descriptor::private(&sid)?,
    };
    // Reserve the whole endpoint, independently of the number of pipe instances.
    // Some Win32 implementations do not enforce FILE_FLAG_FIRST_PIPE_INSTANCE.
    // No thread owns the mutex: its existence is the lease, closed on process loss.
    let lease_name: Vec<_> = format!("Global\\robotou-owner-{:x}\0", Sha256::digest(path))
        .encode_utf16()
        .collect();
    // SAFETY: both pointers remain live for the call. Capture last-error before
    // any other OS calls and transfer each valid handle exactly once.
    let (lease, existing) = unsafe {
        SetLastError(0);
        let handle = CreateMutexW(&endpoint.descriptor.attributes(), 0, lease_name.as_ptr());
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let existing = GetLastError() == ERROR_ALREADY_EXISTS;
        (OwnedHandle::from_raw_handle(handle), existing)
    };
    if existing {
        return Err(io::ErrorKind::AddrInUse.into());
    }
    let waiting = RefCell::new(endpoint.create(true)?);
    Ok(Listener {
        endpoint,
        waiting,
        _lease: lease,
    })
}

pub(crate) fn accept(listener: &Listener) -> io::Result<Stream> {
    let mut slot = listener.waiting.borrow_mut();
    // SAFETY: PIPE_NOWAIT and a synchronous, live server handle. No outstanding
    // overlapped operations or borrowed buffers survive this call.
    if unsafe { ConnectNamedPipe(slot.as_raw_handle(), null_mut()) } == 0 {
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_PIPE_CONNECTED) => {}
            Some(ERROR_PIPE_LISTENING) => return Err(io::ErrorKind::WouldBlock.into()),
            Some(ERROR_NO_DATA) => {
                *slot = listener.endpoint.create(false)?;
                return Err(io::ErrorKind::WouldBlock.into());
            }
            _ => return Err(error),
        }
    }
    let file = std::mem::replace(&mut *slot, listener.endpoint.create(false)?);
    Ok(Stream::new(file))
}

pub(crate) fn accept_child(listener: &Listener, child: &mut Child) -> io::Result<Stream> {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        match accept(listener) {
            Ok(stream) => {
                let mut pid = 0;
                // SAFETY: server end is live and pid is an initialized out parameter.
                if unsafe { GetNamedPipeClientProcessId(stream.file.as_raw_handle(), &mut pid) }
                    == 0
                {
                    return Err(io::Error::last_os_error());
                }
                if pid == child.id() {
                    return Ok(stream);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err),
        }
        if child.try_wait()?.is_some() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if Instant::now() >= until {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn connect(dir: &Path, name: &str) -> io::Result<Stream> {
    let sid = security::account()?;
    let path = address(dir, name, &sid)?;
    let until = Instant::now() + Duration::from_millis(750);
    loop {
        // Anonymous SQOS: even a squatted endpoint cannot impersonate this client.
        let mut opts = OpenOptions::new();
        opts.read(true)
            .write(true)
            .security_qos_flags(SECURITY_ANONYMOUS);
        match opts.open(&path) {
            Ok(file) => {
                security::verify_owner(file.as_raw_handle(), &sid)?;
                // SAFETY: file owns an open client handle; only its wait mode changes.
                if unsafe {
                    SetNamedPipeHandleState(file.as_raw_handle(), &PIPE_NOWAIT, null(), null())
                } == 0
                {
                    return Err(io::Error::last_os_error());
                }
                return Ok(Stream::new(file));
            }
            // A second process can observe the owner's mutex just before
            // CreateNamedPipe publishes its first listener.
            Err(err)
                if (err.kind() == io::ErrorKind::NotFound
                    || err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32))
                    && Instant::now() < until =>
            {
                thread::sleep(Duration::from_millis(10))
            }
            Err(err) => return Err(err),
        }
    }
}

pub(crate) struct Stream {
    file: File,
    timeout: Cell<Duration>,
}

impl Stream {
    fn new(file: File) -> Self {
        Self {
            file,
            timeout: Cell::new(IO_TIMEOUT),
        }
    }
    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.timeout.set(timeout.unwrap_or(IO_TIMEOUT));
        Ok(())
    }
}

pub(crate) fn configure(stream: &Stream) -> io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))
}

// A nonblocking byte pipe can report zero progress when empty or full. Never
// block an owner indefinitely on a stalled display.
fn retry(
    timeout: Duration,
    mut op: impl FnMut() -> io::Result<Option<usize>>,
) -> io::Result<usize> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(n) = op()? {
            return Ok(n);
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(1));
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        retry(self.timeout.get(), || {
            // A zero-byte read need not mean EOF in PIPE_NOWAIT mode. Peek
            // distinguishes an idle connection from an actual disconnect.
            let mut available = 0;
            // SAFETY: the handle is live and only the available count is requested.
            if unsafe {
                PeekNamedPipe(
                    self.file.as_raw_handle(),
                    null_mut(),
                    0,
                    null_mut(),
                    &mut available,
                    null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if available == 0 {
                return Ok(None);
            }
            self.file.read(buf).map(Some)
        })
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Some nonblocking implementations require the entire write to fit.
        // Bound each chunk rather than retrying a frame larger than the pipe.
        let chunk = &buf[..buf.len().min(PIPE_CAPACITY as usize / 2)];
        retry(IO_TIMEOUT, || {
            self.file
                .write(chunk)
                .map(|n| (n > 0 || buf.is_empty()).then_some(n))
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

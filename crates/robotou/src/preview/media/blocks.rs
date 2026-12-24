//! Private random-access bridge. The decoder can request offsets, never paths or commands.
//! One bounded block is cached per player. No TCP listener, media URL or on-disk copy.
use robotou_server::proto::{BlockStamp, MEDIA_BLOCK};
use std::{
    ffi::{c_char, c_int, c_void},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::Command,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

pub(super) type ReadBlock =
    Arc<dyn Fn(u64) -> Result<Option<(Vec<u8>, BlockStamp)>, String> + Send + Sync>;
pub(super) struct Blocks {
    pub read: ReadBlock,
    pub first: Arc<[u8]>,
    pub stamp: BlockStamp,
}

impl Blocks {
    fn serve(&self, mut socket: UnixStream) -> io::Result<()> {
        let mut offset = [0; 8];
        while socket.read_exact(&mut offset).is_ok() {
            let start = u64::from_le_bytes(offset);
            if start >= self.stamp[0] {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let bytes;
            let data = if start == 0 {
                &*self.first
            } else {
                let (block, stamp) = (self.read)(start)
                    .map_err(io::Error::other)?
                    .ok_or(io::ErrorKind::Unsupported)?;
                if stamp != self.stamp {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                bytes = block;
                &bytes[..]
            };
            if data.len() as u64 != (self.stamp[0] - start).min(MEDIA_BLOCK as u64) {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            socket.write_all(data)?;
        }
        Ok(())
    }

    pub fn attach(self: &Arc<Self>, cmd: &mut Command) -> io::Result<(c_int, u64)> {
        let (parent, child) = UnixStream::pair()?;
        let fd = child.as_raw_fd();
        let source = self.clone();
        std::thread::Builder::new()
            .name("media-blocks".into())
            .spawn(move || {
                let _ = source.serve(parent);
            })?;
        // SAFETY: the closure owns the descriptor through spawn and calls only fcntl
        // in the forked child. CLOEXEC is unchanged in the parent and other helpers.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(child.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok((fd, self.stamp[0]))
    }
}

struct Reader {
    socket: UnixStream,
    len: u64,
    pos: u64,
    start: u64,
    data: Vec<u8>,
}
impl Reader {
    fn copy(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || out.is_empty() {
            return Ok(0);
        }
        if self.pos < self.start || self.pos - self.start >= self.data.len() as u64 {
            let start = self.pos;
            self.socket.write_all(&start.to_le_bytes())?;
            let mut data = vec![0; (self.len - start).min(MEDIA_BLOCK as u64) as usize];
            self.socket.read_exact(&mut data)?;
            self.data = data;
            self.start = start;
        }
        let from = (self.pos - self.start) as usize;
        let n = out.len().min(self.data.len() - from);
        out[..n].copy_from_slice(&self.data[from..from + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

// Each __media_v1 process owns exactly one decoder. Keep its stream valid until process exit.
static STREAM: OnceLock<Mutex<Reader>> = OnceLock::new();
pub(super) fn init(fd: c_int, len: u64) -> io::Result<()> {
    if fd < 3 || len == 0 || len > i64::MAX as u64 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: fcntl validates fd and hands us a new owned descriptor on success.
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: exclusively owned duplicate. peer_addr rejects non-sockets.
    let socket = unsafe { UnixStream::from_raw_fd(copy) };
    socket.peer_addr()?;
    socket.set_read_timeout(Some(Duration::from_secs(30)))?;
    socket.set_write_timeout(Some(Duration::from_secs(10)))?;
    STREAM
        .set(Mutex::new(Reader {
            socket,
            len,
            pos: 0,
            start: 0,
            data: Vec::new(),
        }))
        .map_err(|_| io::ErrorKind::AlreadyExists.into())
}

// libmpv stream_cb.h, client API 2.x. All callbacks are serialized by the mutex.
#[repr(C)]
pub(super) struct Info {
    cookie: *mut c_void,
    read: unsafe extern "C" fn(*mut c_void, *mut c_char, u64) -> i64,
    seek: unsafe extern "C" fn(*mut c_void, i64) -> i64,
    size: unsafe extern "C" fn(*mut c_void) -> i64,
    close: unsafe extern "C" fn(*mut c_void),
    cancel: Option<unsafe extern "C" fn(*mut c_void)>,
}
pub(super) type Open = unsafe extern "C" fn(*mut c_void, *mut c_char, *mut Info) -> c_int;
unsafe extern "C" fn read(_cookie: *mut c_void, buf: *mut c_char, count: u64) -> i64 {
    let Some(mut r) = STREAM.get().and_then(|s| s.lock().ok()) else {
        return -1;
    };
    if count == 0 {
        return 0;
    }
    if buf.is_null() {
        return -1;
    }
    // SAFETY: libmpv supplies count writable bytes for this callback only.
    let out = unsafe {
        std::slice::from_raw_parts_mut(buf.cast::<u8>(), count.min(MEDIA_BLOCK as u64) as usize)
    };
    r.copy(out).map_or(-1, |n| n as i64)
}
unsafe extern "C" fn seek(_cookie: *mut c_void, pos: i64) -> i64 {
    let Some(mut r) = STREAM.get().and_then(|s| s.lock().ok()) else {
        return -1;
    };
    if pos < 0 || pos as u64 > r.len {
        return -1;
    }
    r.pos = pos as u64;
    pos
}
unsafe extern "C" fn size(_cookie: *mut c_void) -> i64 {
    STREAM
        .get()
        .and_then(|s| s.lock().ok())
        .map_or(-1, |r| r.len as i64)
}
unsafe extern "C" fn close(_cookie: *mut c_void) {}
pub(super) unsafe extern "C" fn open(
    _user: *mut c_void,
    _uri: *mut c_char,
    info: *mut Info,
) -> c_int {
    if info.is_null() || STREAM.get().is_none() {
        return -13;
    }
    // SAFETY: libmpv provides writable storage for the complete callback table.
    unsafe {
        info.write(Info {
            cookie: std::ptr::null_mut(),
            read,
            seek,
            size,
            close,
            cancel: None,
        });
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decoder_seeks_by_offset_and_rejects_replaced_file() {
        let (parent, socket) = UnixStream::pair().unwrap();
        let size = 5u64 << 30;
        let mut stamp = [0; 7];
        stamp[0] = size;
        let source = Blocks {
            first: vec![7; MEDIA_BLOCK].into(),
            stamp,
            read: Arc::new(move |start| {
                let mut current = stamp;
                if start != size - 4 {
                    current[1] += 1;
                }
                Ok(Some((b"tail".to_vec(), current)))
            }),
        };
        let server = std::thread::spawn(move || source.serve(parent));
        let mut r = Reader {
            socket,
            len: size,
            pos: 0,
            start: 0,
            data: Vec::new(),
        };
        let mut bytes = [0; 4];
        assert_eq!(r.copy(&mut bytes).unwrap(), 4);
        assert_eq!(bytes, [7; 4]);
        r.pos = size - 4;
        assert_eq!(r.copy(&mut bytes).unwrap(), 4);
        assert_eq!(&bytes, b"tail");
        assert_eq!(r.copy(&mut bytes).unwrap(), 0);
        r.pos = 1000000;
        assert!(r.copy(&mut bytes).is_err());
        assert_eq!(
            server.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}

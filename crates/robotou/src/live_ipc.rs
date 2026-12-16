//! Same-UID, Linux-only workspace peer transport. No filesystem socket to unlink.
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

const MAX_MESSAGE: usize = 8 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_RETRY: Duration = Duration::from_millis(20);

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn address(data_dir: &Path, name: &str) -> io::Result<[u8; 32]> {
    if !robotou_core::session::valid_session_name(name) {
        return Err(invalid("invalid session name"));
    }
    let canonical = std::fs::canonicalize(data_dir)?;
    let mut hash = Sha256::new();
    hash.update(b"robotou-live-ipc-v1\0");
    hash.update(rustix::process::geteuid().as_raw().to_be_bytes());
    hash.update((canonical.as_os_str().as_bytes().len() as u64).to_be_bytes());
    hash.update(canonical.as_os_str().as_bytes());
    hash.update(name.to_ascii_lowercase());
    Ok(hash.finalize().into())
}

fn configure(stream: &UnixStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))
}

fn validate_peer(stream: &UnixStream) -> io::Result<()> {
    let credentials = rustix::net::sockopt::socket_peercred(stream).map_err(io::Error::from)?;
    if credentials.uid != rustix::process::geteuid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "IPC peer has a different effective user ID",
        ));
    }
    Ok(())
}

pub(crate) fn listen(data_dir: &Path, name: &str) -> io::Result<UnixListener> {
    let address = SocketAddr::from_abstract_name(address(data_dir, name)?)?;
    let listener = UnixListener::bind_addr(&address)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

pub(crate) fn accept(listener: &UnixListener) -> io::Result<UnixStream> {
    let (stream, _) = listener.accept()?;
    configure(&stream)?;
    validate_peer(&stream)?;
    Ok(stream)
}

pub(crate) fn connect(data_dir: &Path, name: &str) -> io::Result<UnixStream> {
    use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let addr = SocketAddrUnix::new_abstract_name(&address(data_dir, name)?)?;
    let deadline = Instant::now() + Duration::from_millis(750);
    loop {
        // A full listen backlog must not hang a second launcher.
        let fd = net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?;
        match net::connect(&fd, &addr).map_err(io::Error::from) {
            Ok(()) => {
                let stream = UnixStream::from(fd);
                configure(&stream)?;
                validate_peer(&stream)?;
                return Ok(stream);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::AddrNotAvailable
                ) && Instant::now() < deadline =>
            {
                thread::sleep(CONNECT_RETRY);
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn send<T: serde::Serialize>(stream: &mut UnixStream, value: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if payload.is_empty() || payload.len() > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC message length is invalid",
        ));
    }
    stream.write_all(&(payload.len() as u32).to_be_bytes())?;
    stream.write_all(&payload)
}

pub(crate) fn recv<T: serde::de::DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let length = u32::from_be_bytes(header) as usize;
    if length == 0 || length > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC message length is invalid",
        ));
    }
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload)?;
    serde_json::from_slice(&payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Shutdown;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn name(label: &str) -> String {
        format!(
            "ipc-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn accept_wait(listener: &UnixListener) -> UnixStream {
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            match accept(listener) {
                Ok(stream) => return stream,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(CONNECT_RETRY)
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        }
    }

    #[test]
    fn roundtrip() {
        let session = name("roundtrip");
        let listener = listen(Path::new("."), &session).unwrap();
        let client_name = session.clone();
        let client = thread::spawn(move || {
            let mut stream = connect(Path::new("."), &client_name).unwrap();
            send(&mut stream, &vec!["hello", "world"]).unwrap();
            recv::<u32>(&mut stream).unwrap()
        });
        let mut stream = accept_wait(&listener);
        assert_eq!(
            recv::<Vec<String>>(&mut stream).unwrap(),
            ["hello", "world"]
        );
        send(&mut stream, &42_u32).unwrap();
        assert_eq!(client.join().unwrap(), 42);
    }

    #[test]
    fn duplicate_bind_and_drop_removes_endpoint() {
        let session = name("lifecycle");
        let listener = listen(Path::new("."), &session).unwrap();
        assert_eq!(
            listen(Path::new("."), &session).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
        drop(listener);
        listen(Path::new("."), &session).unwrap();
    }

    #[test]
    fn session_names_are_case_equivalent() {
        let session = name("case");
        let listener = listen(Path::new("."), &session.to_ascii_uppercase()).unwrap();
        let client_name = session.to_ascii_lowercase();
        let client = thread::spawn(move || connect(Path::new("."), &client_name).unwrap());
        accept_wait(&listener);
        client.join().unwrap();
    }

    fn bad_frame(bytes: &[u8]) -> io::ErrorKind {
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        configure(&reader).unwrap();
        writer.write_all(bytes).unwrap();
        writer.shutdown(Shutdown::Write).unwrap();
        recv::<serde_json::Value>(&mut reader).unwrap_err().kind()
    }

    #[test]
    fn rejects_bad_frames() {
        assert_eq!(bad_frame(&0_u32.to_be_bytes()), io::ErrorKind::InvalidData);
        assert_eq!(
            bad_frame(&((MAX_MESSAGE as u32) + 1).to_be_bytes()),
            io::ErrorKind::InvalidData
        );
        assert_eq!(bad_frame(&[0, 0, 0, 2, b'{']), io::ErrorKind::UnexpectedEof);
        assert_eq!(bad_frame(&[0, 0, 0, 1, b'{']), io::ErrorKind::InvalidData);
    }
}

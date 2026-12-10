//! A small, synchronous SFTP version 3 client (draft-ietf-secsh-filexfer-02), as ADR 0001 chose:
//! it speaks over the stdin and stdout of `ssh -s <host> sftp`, so the user's `ssh` does the login
//! and robotou never parses the human-readable output of the `sftp` program.
//!
//! One request is in flight at a time. The client is meant to be owned by one worker thread; the
//! UI never waits on it.
//!
//! Paths are text: a file name that is not valid UTF-8 is left out of directory listings, as local
//! workspace paths are.

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread;

use robotou_core::t;
use thiserror::Error;

use crate::ssh::{classify, SshError};

// Packet types.
const FXP_INIT: u8 = 1;
const FXP_VERSION: u8 = 2;
const FXP_OPEN: u8 = 3;
const FXP_CLOSE: u8 = 4;
const FXP_READ: u8 = 5;
const FXP_WRITE: u8 = 6;
const FXP_LSTAT: u8 = 7;
const FXP_SETSTAT: u8 = 9;
const FXP_OPENDIR: u8 = 11;
const FXP_READDIR: u8 = 12;
const FXP_REMOVE: u8 = 13;
const FXP_MKDIR: u8 = 14;
const FXP_RMDIR: u8 = 15;
const FXP_REALPATH: u8 = 16;
const FXP_STAT: u8 = 17;
const FXP_RENAME: u8 = 18;
const FXP_STATUS: u8 = 101;
const FXP_HANDLE: u8 = 102;
const FXP_DATA: u8 = 103;
const FXP_NAME: u8 = 104;
const FXP_ATTRS: u8 = 105;
const FXP_EXTENDED: u8 = 200;

// Open flags.
const FXF_READ: u32 = 0x01;
const FXF_WRITE: u32 = 0x02;
const FXF_CREAT: u32 = 0x08;
const FXF_TRUNC: u32 = 0x10;
const FXF_EXCL: u32 = 0x20;

// Attribute flags.
const ATTR_SIZE: u32 = 0x01;
const ATTR_UIDGID: u32 = 0x02;
const ATTR_PERMISSIONS: u32 = 0x04;
const ATTR_ACMODTIME: u32 = 0x08;
const ATTR_EXTENDED: u32 = 0x8000_0000;

/// Status codes a server sends.
pub mod status {
    pub const OK: u32 = 0;
    pub const EOF: u32 = 1;
    pub const NO_SUCH_FILE: u32 = 2;
    pub const PERMISSION_DENIED: u32 = 3;
    pub const FAILURE: u32 = 4;
    pub const OP_UNSUPPORTED: u32 = 8;
}

/// The OpenSSH extension for a rename that replaces the target in one step.
const POSIX_RENAME: &str = "posix-rename@openssh.com";

/// Bytes asked for, or sent, per read or write request. OpenSSH accepts up to 256 KiB packets.
const CHUNK: u32 = 32 * 1024;
/// The largest packet accepted from a server.
const MAX_PACKET: u32 = 1024 * 1024;

/// Why an SFTP operation failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SftpError {
    /// `ssh` could not log in or start the SFTP subsystem.
    #[error(transparent)]
    Ssh(#[from] SshError),
    /// The server refused the request.
    #[error("{}", t!("{message} (sftp status {code})", message = .message, code = .code))]
    Status { code: u32, message: String },
    /// The server sent something this client cannot read.
    #[error("sftp protocol error: {0}")]
    Protocol(String),
    /// The channel to the server broke.
    #[error("{}", t!("sftp channel closed: {why}", why = .0))]
    Io(String),
    /// A file is larger than the caller allowed.
    #[error("{}", t!("file is larger than {limit} bytes", limit = .0))]
    TooLarge(u64),
}

impl SftpError {
    /// Whether the path does not exist.
    pub fn is_not_found(&self) -> bool {
        matches!(self, SftpError::Status { code, .. } if *code == status::NO_SUCH_FILE)
    }

    /// Whether the channel is gone, so later requests on it fail too.
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            SftpError::Ssh(_) | SftpError::Protocol(_) | SftpError::Io(_)
        )
    }
}

impl From<io::Error> for SftpError {
    fn from(err: io::Error) -> SftpError {
        SftpError::Io(err.to_string())
    }
}

/// File attributes; a field is `None` when the server did not send it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attrs {
    pub size: Option<u64>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    /// The POSIX mode, file type bits included.
    pub permissions: Option<u32>,
    pub atime: Option<u32>,
    pub mtime: Option<u32>,
}

impl Attrs {
    fn file_type(&self) -> Option<u32> {
        self.permissions.map(|p| p & 0o170000)
    }

    pub fn is_dir(&self) -> bool {
        self.file_type() == Some(0o040000)
    }

    pub fn is_file(&self) -> bool {
        self.file_type() == Some(0o100000)
    }

    pub fn is_symlink(&self) -> bool {
        self.file_type() == Some(0o120000)
    }
}

/// One directory entry. `.` and `..` are never listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// As the server gives them, which for OpenSSH is the entry itself (`lstat`), so a symlink
    /// reports as a symlink.
    pub attrs: Attrs,
}

/// An outgoing packet body.
struct Packet(Vec<u8>);

impl Packet {
    fn new(kind: u8) -> Packet {
        Packet(vec![kind])
    }

    fn u32(mut self, v: u32) -> Packet {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }

    fn u64(mut self, v: u64) -> Packet {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }

    fn bytes(self, b: &[u8]) -> Packet {
        let mut p = self.u32(b.len() as u32);
        p.0.extend_from_slice(b);
        p
    }

    fn str(self, s: &str) -> Packet {
        self.bytes(s.as_bytes())
    }

    fn attrs(self, attrs: &Attrs) -> Packet {
        let mut flags = 0;
        if attrs.size.is_some() {
            flags |= ATTR_SIZE;
        }
        if attrs.permissions.is_some() {
            flags |= ATTR_PERMISSIONS;
        }
        let mut p = self.u32(flags);
        if let Some(size) = attrs.size {
            p = p.u64(size);
        }
        if let Some(perm) = attrs.permissions {
            p = p.u32(perm);
        }
        p
    }
}

/// Reads the fields of an incoming packet body.
struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], SftpError> {
        if self.data.len() < n {
            return Err(SftpError::Protocol("packet ends early".into()));
        }
        let (head, rest) = self.data.split_at(n);
        self.data = rest;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, SftpError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, SftpError> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, SftpError> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn bytes(&mut self) -> Result<&'a [u8], SftpError> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    fn string(&mut self) -> Result<String, SftpError> {
        Ok(String::from_utf8_lossy(self.bytes()?).into_owned())
    }

    fn attrs(&mut self) -> Result<Attrs, SftpError> {
        let flags = self.u32()?;
        let mut a = Attrs::default();
        if flags & ATTR_SIZE != 0 {
            a.size = Some(self.u64()?);
        }
        if flags & ATTR_UIDGID != 0 {
            a.uid = Some(self.u32()?);
            a.gid = Some(self.u32()?);
        }
        if flags & ATTR_PERMISSIONS != 0 {
            a.permissions = Some(self.u32()?);
        }
        if flags & ATTR_ACMODTIME != 0 {
            a.atime = Some(self.u32()?);
            a.mtime = Some(self.u32()?);
        }
        if flags & ATTR_EXTENDED != 0 {
            for _ in 0..self.u32()? {
                self.bytes()?;
                self.bytes()?;
            }
        }
        Ok(a)
    }
}

/// An SFTP v3 client over any byte channel.
pub struct SftpClient<R: Read, W: Write> {
    reader: R,
    writer: W,
    next_id: u32,
    extensions: Vec<(String, String)>,
}

impl<R: Read, W: Write> SftpClient<R, W> {
    /// Sends `INIT` and reads the server's `VERSION`.
    pub fn handshake(reader: R, writer: W) -> Result<SftpClient<R, W>, SftpError> {
        let mut client = SftpClient {
            reader,
            writer,
            next_id: 1,
            extensions: Vec::new(),
        };
        client.send(Packet::new(FXP_INIT).u32(3))?;
        let body = client.receive()?;
        let mut r = Reader { data: &body };
        if r.u8()? != FXP_VERSION {
            return Err(SftpError::Protocol("no VERSION reply to INIT".into()));
        }
        let version = r.u32()?;
        if version != 3 {
            return Err(SftpError::Protocol(format!(
                "server speaks version {version}, not 3"
            )));
        }
        while !r.data.is_empty() {
            let name = r.string()?;
            let data = r.string()?;
            client.extensions.push((name, data));
        }
        Ok(client)
    }

    /// Whether the server announced the extension `name`.
    pub fn has_extension(&self, name: &str) -> bool {
        self.extensions.iter().any(|(n, _)| n == name)
    }

    fn send(&mut self, packet: Packet) -> Result<(), SftpError> {
        self.writer
            .write_all(&(packet.0.len() as u32).to_be_bytes())?;
        self.writer.write_all(&packet.0)?;
        self.writer.flush()?;
        Ok(())
    }

    fn receive(&mut self) -> Result<Vec<u8>, SftpError> {
        let mut len = [0u8; 4];
        self.reader.read_exact(&mut len)?;
        let len = u32::from_be_bytes(len);
        if len == 0 || len > MAX_PACKET {
            return Err(SftpError::Protocol(format!("bad packet length {len}")));
        }
        let mut body = vec![0u8; len as usize];
        self.reader.read_exact(&mut body)?;
        Ok(body)
    }

    /// Sends a request of type `kind` whose fields `fill` adds, and returns the reply's type and
    /// remaining body.
    fn request(
        &mut self,
        kind: u8,
        fill: impl FnOnce(Packet) -> Packet,
    ) -> Result<(u8, Vec<u8>), SftpError> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.send(fill(Packet::new(kind).u32(id)))?;
        let body = self.receive()?;
        let mut r = Reader { data: &body };
        let reply = r.u8()?;
        let reply_id = r.u32()?;
        if reply_id != id {
            return Err(SftpError::Protocol(format!(
                "reply to request {reply_id}, expected {id}"
            )));
        }
        let rest = r.data.to_vec();
        Ok((reply, rest))
    }

    /// `Ok(code)` for a STATUS reply with a code in `accept`; the refusal otherwise.
    fn status(reply: u8, body: &[u8], accept: &[u32]) -> Result<u32, SftpError> {
        if reply == FXP_STATUS {
            if let Ok(code) = (Reader { data: body }).u32() {
                if accept.contains(&code) {
                    return Ok(code);
                }
            }
        }
        Err(refusal(reply, body, "STATUS"))
    }

    fn expect_ok(
        &mut self,
        kind: u8,
        fill: impl FnOnce(Packet) -> Packet,
    ) -> Result<(), SftpError> {
        let (reply, body) = self.request(kind, fill)?;
        Self::status(reply, &body, &[status::OK]).map(|_| ())
    }

    fn handle(
        &mut self,
        kind: u8,
        fill: impl FnOnce(Packet) -> Packet,
    ) -> Result<Vec<u8>, SftpError> {
        let (reply, body) = self.request(kind, fill)?;
        if reply != FXP_HANDLE {
            return Err(refusal(reply, &body, "HANDLE"));
        }
        Ok(Reader { data: &body }.bytes()?.to_vec())
    }

    fn attrs_reply(&mut self, kind: u8, path: &str) -> Result<Attrs, SftpError> {
        let (reply, body) = self.request(kind, |p| p.str(path))?;
        if reply != FXP_ATTRS {
            return Err(refusal(reply, &body, "ATTRS"));
        }
        Reader { data: &body }.attrs()
    }

    fn close(&mut self, handle: &[u8]) -> Result<(), SftpError> {
        self.expect_ok(FXP_CLOSE, |p| p.bytes(handle))
    }

    /// The canonical absolute form of `path` (`.` gives the login directory).
    pub fn realpath(&mut self, path: &str) -> Result<String, SftpError> {
        let (reply, body) = self.request(FXP_REALPATH, |p| p.str(path))?;
        if reply != FXP_NAME {
            return Err(refusal(reply, &body, "NAME"));
        }
        let mut r = Reader { data: &body };
        if r.u32()? != 1 {
            return Err(SftpError::Protocol(
                "REALPATH gave other than one name".into(),
            ));
        }
        r.string()
    }

    /// The attributes of `path`, following a symlink.
    pub fn stat(&mut self, path: &str) -> Result<Attrs, SftpError> {
        self.attrs_reply(FXP_STAT, path)
    }

    /// The attributes of `path` itself, not following a symlink.
    pub fn lstat(&mut self, path: &str) -> Result<Attrs, SftpError> {
        self.attrs_reply(FXP_LSTAT, path)
    }

    /// The entries of the directory `path`, in the server's order, without `.` and `..`.
    pub fn read_dir(&mut self, path: &str) -> Result<Vec<Entry>, SftpError> {
        let handle = self.handle(FXP_OPENDIR, |p| p.str(path))?;
        let listed = self.read_dir_entries(&handle);
        let closed = self.close(&handle);
        let entries = listed?;
        closed?;
        Ok(entries)
    }

    fn read_dir_entries(&mut self, handle: &[u8]) -> Result<Vec<Entry>, SftpError> {
        let mut entries = Vec::new();
        loop {
            let (reply, body) = self.request(FXP_READDIR, |p| p.bytes(handle))?;
            if reply != FXP_NAME {
                Self::status(reply, &body, &[status::EOF])?;
                return Ok(entries);
            }
            let mut r = Reader { data: &body };
            for _ in 0..r.u32()? {
                let name = r.bytes()?;
                let _long_name = r.bytes()?;
                let attrs = r.attrs()?;
                let Ok(name) = std::str::from_utf8(name) else {
                    continue;
                };
                if name != "." && name != ".." {
                    entries.push(Entry {
                        name: name.to_string(),
                        attrs,
                    });
                }
            }
        }
    }

    /// The whole contents of the file `path`; [`SftpError::TooLarge`] past `limit` bytes.
    pub fn read_file(&mut self, path: &str, limit: u64) -> Result<Vec<u8>, SftpError> {
        let handle = self.handle(FXP_OPEN, |p| {
            p.str(path).u32(FXF_READ).attrs(&Attrs::default())
        })?;
        let read = self.read_handle(&handle, limit);
        let closed = self.close(&handle);
        let data = read?;
        closed?;
        Ok(data)
    }

    fn read_handle(&mut self, handle: &[u8], limit: u64) -> Result<Vec<u8>, SftpError> {
        let mut data = Vec::new();
        loop {
            let offset = data.len() as u64;
            let (reply, body) =
                self.request(FXP_READ, |p| p.bytes(handle).u64(offset).u32(CHUNK))?;
            if reply != FXP_DATA {
                Self::status(reply, &body, &[status::EOF])?;
                return Ok(data);
            }
            let chunk = Reader { data: &body }.bytes()?;
            if chunk.is_empty() {
                return Err(SftpError::Protocol("empty DATA reply".into()));
            }
            if offset + chunk.len() as u64 > limit {
                return Err(SftpError::TooLarge(limit));
            }
            data.extend_from_slice(chunk);
        }
    }

    /// Writes `data` as the whole contents of `path`, creating it with `permissions` (the mode
    /// bits, e.g. `0o644`) when it does not exist. With `exclusive`, an existing file is an error
    /// and is left alone.
    pub fn write_file(
        &mut self,
        path: &str,
        data: &[u8],
        permissions: u32,
        exclusive: bool,
    ) -> Result<(), SftpError> {
        self.write_file_with(path, data, permissions, exclusive, &mut |_| true)
    }

    /// [`SftpClient::write_file`], telling `on` the bytes written so far; `on` returning false
    /// stops it. When `exclusive`, a file this call made and could not finish is removed; any
    /// other is left as the failure left it.
    pub fn write_file_with(
        &mut self,
        path: &str,
        data: &[u8],
        permissions: u32,
        exclusive: bool,
        on: &mut dyn FnMut(u64) -> bool,
    ) -> Result<(), SftpError> {
        let mut flags = FXF_WRITE | FXF_CREAT | FXF_TRUNC;
        if exclusive {
            flags |= FXF_EXCL;
        }
        let attrs = Attrs {
            permissions: Some(permissions & 0o7777),
            ..Attrs::default()
        };
        let handle = self.handle(FXP_OPEN, |p| p.str(path).u32(flags).attrs(&attrs))?;
        let written = self.write_handle(&handle, data, on);
        let closed = self.close(&handle);
        let result = written.and(closed);
        if result.is_err() && exclusive {
            // Made by the open above: nobody else's.
            let _ = self.remove(path);
        }
        result
    }

    fn write_handle(
        &mut self,
        handle: &[u8],
        data: &[u8],
        on: &mut dyn FnMut(u64) -> bool,
    ) -> Result<(), SftpError> {
        for (i, chunk) in data.chunks(CHUNK as usize).enumerate() {
            let offset = i as u64 * CHUNK as u64;
            self.expect_ok(FXP_WRITE, |p| p.bytes(handle).u64(offset).bytes(chunk))?;
            if !on(offset + chunk.len() as u64) {
                return Err(SftpError::Io(t!("stopped")));
            }
        }
        Ok(())
    }

    /// Renames `from` to `to`. With the OpenSSH `posix-rename` extension an existing `to` is
    /// replaced in one step; plain SFTP v3 refuses to replace it.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), SftpError> {
        if self.has_extension(POSIX_RENAME) {
            self.expect_ok(FXP_EXTENDED, |p| p.str(POSIX_RENAME).str(from).str(to))
        } else {
            self.expect_ok(FXP_RENAME, |p| p.str(from).str(to))
        }
    }

    /// Whether [`SftpClient::rename`] replaces an existing target.
    pub fn rename_replaces(&self) -> bool {
        self.has_extension(POSIX_RENAME)
    }

    /// Removes the file `path`.
    pub fn remove(&mut self, path: &str) -> Result<(), SftpError> {
        self.expect_ok(FXP_REMOVE, |p| p.str(path))
    }

    /// Creates the directory `path` with `permissions` (e.g. `0o755`).
    pub fn mkdir(&mut self, path: &str, permissions: u32) -> Result<(), SftpError> {
        let attrs = Attrs {
            permissions: Some(permissions & 0o7777),
            ..Attrs::default()
        };
        self.expect_ok(FXP_MKDIR, |p| p.str(path).attrs(&attrs))
    }

    /// Sets the mode bits of `path` (e.g. `0o644`), which the server's umask does not touch.
    pub fn set_permissions(&mut self, path: &str, permissions: u32) -> Result<(), SftpError> {
        let attrs = Attrs {
            permissions: Some(permissions & 0o7777),
            ..Attrs::default()
        };
        self.expect_ok(FXP_SETSTAT, |p| p.str(path).attrs(&attrs))
    }

    /// Removes the empty directory `path`.
    pub fn rmdir(&mut self, path: &str) -> Result<(), SftpError> {
        self.expect_ok(FXP_RMDIR, |p| p.str(path))
    }
}

/// The error for a reply that is not the one wanted: the server's refusal when it is a STATUS,
/// a protocol error otherwise.
fn refusal(reply: u8, body: &[u8], wanted: &str) -> SftpError {
    if reply == FXP_STATUS {
        let mut r = Reader { data: body };
        if let Ok(code) = r.u32() {
            let message = r.string().unwrap_or_default();
            return SftpError::Status {
                code,
                message: if message.is_empty() {
                    default_message(code)
                } else {
                    message
                },
            };
        }
    }
    unexpected(reply, wanted)
}

fn unexpected(reply: u8, wanted: &str) -> SftpError {
    SftpError::Protocol(format!("reply type {reply}, expected {wanted}"))
}

fn default_message(code: u32) -> String {
    match code {
        status::EOF => t!("end of file"),
        status::NO_SUCH_FILE => t!("no such file"),
        status::PERMISSION_DENIED => t!("permission denied"),
        status::OP_UNSUPPORTED => t!("operation not supported"),
        _ => t!("failure"),
    }
}

/// An SFTP session over a child process: `ssh -s <host> sftp`, or in tests a local `sftp-server`.
/// Dropping it ends the process.
pub struct Sftp {
    client: SftpClient<BufReader<ChildStdout>, BufWriter<ChildStdin>>,
    child: Child,
}

impl Sftp {
    /// Starts `command` with piped stdio and does the SFTP handshake. When the process fails
    /// before the handshake (a failed `ssh` login, say), the error says why.
    pub fn spawn(mut command: Command) -> Result<Sftp, SftpError> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| match err.kind() {
                io::ErrorKind::NotFound => SftpError::Ssh(SshError::NotFound),
                _ => SftpError::Io(err.to_string()),
            })?;
        let stdin = BufWriter::new(child.stdin.take().expect("piped stdin"));
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        // Keep the last of stderr for error reports without letting it fill the pipe.
        let mut stderr = child.stderr.take().expect("piped stderr");
        let stderr = thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stderr.read_to_end(&mut text);
            let keep = text.len().saturating_sub(4096);
            String::from_utf8_lossy(&text[keep..]).into_owned()
        });
        match SftpClient::handshake(stdout, stdin) {
            Ok(client) => {
                // stderr is drained until the process ends; nothing reads it further.
                drop(stderr);
                Ok(Sftp { client, child })
            }
            Err(err) => {
                let _ = child.kill();
                let status = child.wait().ok().and_then(|s| s.code());
                let text = stderr.join().unwrap_or_default();
                Err(match (status, err) {
                    (Some(255), _) => SftpError::Ssh(classify(&text)),
                    (_, SftpError::Io(_)) if !text.trim().is_empty() => {
                        SftpError::Io(text.trim().to_string())
                    }
                    (_, err) => err,
                })
            }
        }
    }

    /// The client, for requests.
    pub fn client(&mut self) -> &mut SftpClient<BufReader<ChildStdout>, BufWriter<ChildStdin>> {
        &mut self.client
    }
}

impl Drop for Sftp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// The reply bytes of a scripted server: each body gets its length prefix.
    fn script(bodies: &[Vec<u8>]) -> Cursor<Vec<u8>> {
        let mut out = Vec::new();
        for body in bodies {
            out.extend_from_slice(&(body.len() as u32).to_be_bytes());
            out.extend_from_slice(body);
        }
        Cursor::new(out)
    }

    fn version(extensions: &[(&str, &str)]) -> Vec<u8> {
        let mut p = Packet::new(FXP_VERSION).u32(3);
        for (n, d) in extensions {
            p = p.str(n).str(d);
        }
        p.0
    }

    fn status_reply(id: u32, code: u32, message: &str) -> Vec<u8> {
        Packet::new(FXP_STATUS)
            .u32(id)
            .u32(code)
            .str(message)
            .str("")
            .0
    }

    fn client(replies: &[Vec<u8>]) -> SftpClient<Cursor<Vec<u8>>, Vec<u8>> {
        let mut all = vec![version(&[(POSIX_RENAME, "1")])];
        all.extend_from_slice(replies);
        SftpClient::handshake(script(&all), Vec::new()).unwrap()
    }

    #[test]
    fn the_handshake_sends_version_3_and_reads_extensions() {
        let c = client(&[]);
        // length 5, INIT, version 3
        assert_eq!(c.writer, [0, 0, 0, 5, FXP_INIT, 0, 0, 0, 3]);
        assert!(c.has_extension(POSIX_RENAME));
        assert!(c.rename_replaces());
        let old = SftpClient::handshake(script(&[Packet::new(FXP_VERSION).u32(2).0]), Vec::new());
        assert!(matches!(old, Err(SftpError::Protocol(_))));
    }

    #[test]
    fn requests_are_framed_with_increasing_ids() {
        let mut c = client(&[
            status_reply(1, status::OK, ""),
            status_reply(2, status::OK, ""),
        ]);
        c.writer.clear();
        c.remove("/a").unwrap();
        c.rmdir("/b").unwrap();
        let expect = [
            Packet::new(FXP_REMOVE).u32(1).str("/a").0,
            Packet::new(FXP_RMDIR).u32(2).str("/b").0,
        ];
        let mut want = Vec::new();
        for body in expect {
            want.extend_from_slice(&(body.len() as u32).to_be_bytes());
            want.extend_from_slice(&body);
        }
        assert_eq!(c.writer, want);
    }

    #[test]
    fn a_refusal_carries_its_code_and_message() {
        let mut c = client(&[status_reply(1, status::NO_SUCH_FILE, "No such file")]);
        let err = c.stat("/nope").unwrap_err();
        assert!(err.is_not_found(), "{err:?}");
        assert!(!err.is_fatal());
        assert_eq!(err.to_string(), "No such file (sftp status 2)");
        // A status without a message gets a readable one.
        let mut c = client(&[Packet::new(FXP_STATUS).u32(1).u32(3).0]);
        assert_eq!(
            c.remove("/x").unwrap_err().to_string(),
            "permission denied (sftp status 3)"
        );
    }

    #[test]
    fn a_reply_to_another_request_or_a_bad_packet_is_a_protocol_error() {
        let mut c = client(&[status_reply(7, status::OK, "")]);
        let err = c.remove("/a").unwrap_err();
        assert!(
            matches!(err, SftpError::Protocol(_)) && err.is_fatal(),
            "{err:?}"
        );

        let mut c = client(&[Packet::new(FXP_ATTRS).u32(1).u32(ATTR_SIZE).0]);
        assert!(
            matches!(c.stat("/a"), Err(SftpError::Protocol(_))),
            "cut-off attrs"
        );

        let mut reader = script(&[version(&[])]);
        reader
            .get_mut()
            .extend_from_slice(&(MAX_PACKET + 1).to_be_bytes());
        let mut c = SftpClient::handshake(reader, Vec::new()).unwrap();
        assert!(
            matches!(c.stat("/a"), Err(SftpError::Protocol(_))),
            "huge packet"
        );
    }

    #[test]
    fn a_closed_channel_is_an_io_error() {
        let mut c = client(&[]);
        let err = c.stat("/a").unwrap_err();
        assert!(matches!(err, SftpError::Io(_)) && err.is_fatal(), "{err:?}");
    }

    #[test]
    fn attrs_decode_every_field_and_skip_extensions() {
        let body = Packet::new(FXP_ATTRS)
            .u32(1)
            .u32(ATTR_SIZE | ATTR_UIDGID | ATTR_PERMISSIONS | ATTR_ACMODTIME | ATTR_EXTENDED)
            .u64(42)
            .u32(1000)
            .u32(100)
            .u32(0o100644)
            .u32(5)
            .u32(6)
            .u32(1)
            .str("x@y")
            .str("z")
            .0;
        let mut c = client(&[body]);
        let a = c.stat("/f").unwrap();
        assert_eq!(
            a,
            Attrs {
                size: Some(42),
                uid: Some(1000),
                gid: Some(100),
                permissions: Some(0o100644),
                atime: Some(5),
                mtime: Some(6),
            }
        );
        assert!(a.is_file() && !a.is_dir() && !a.is_symlink());
    }

    #[test]
    fn read_dir_skips_dot_entries_and_names_that_are_not_text() {
        let entry = |p: Packet, name: &[u8]| {
            p.bytes(name)
                .str("drwxr-xr-x ...")
                .u32(ATTR_PERMISSIONS)
                .u32(0o040755)
        };
        let first = entry(
            entry(entry(Packet::new(FXP_NAME).u32(2).u32(3), b"."), b"src"),
            b"\xff\xfe",
        )
        .0;
        let second = entry(Packet::new(FXP_NAME).u32(3).u32(1), b"..").0;
        let mut c = client(&[
            Packet::new(FXP_HANDLE).u32(1).bytes(b"h").0,
            first,
            second,
            status_reply(4, status::EOF, ""),
            status_reply(5, status::OK, ""),
        ]);
        let entries = c.read_dir("/p").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "src");
        assert!(entries[0].attrs.is_dir());
    }

    #[test]
    fn read_file_stops_at_the_limit_and_still_closes() {
        let mut c = client(&[
            Packet::new(FXP_HANDLE).u32(1).bytes(b"h").0,
            Packet::new(FXP_DATA).u32(2).bytes(b"hello").0,
            status_reply(3, status::OK, ""),
        ]);
        assert_eq!(c.read_file("/f", 4), Err(SftpError::TooLarge(4)));
        // The CLOSE went out after the oversized read.
        let tail = Packet::new(FXP_CLOSE).u32(3).bytes(b"h").0;
        assert!(c.writer.ends_with(&tail));
    }

    #[test]
    fn write_file_sends_chunks_at_their_offsets() {
        let data = vec![7u8; CHUNK as usize + 10];
        let mut c = client(&[
            Packet::new(FXP_HANDLE).u32(1).bytes(b"h").0,
            status_reply(2, status::OK, ""),
            status_reply(3, status::OK, ""),
            status_reply(4, status::OK, ""),
        ]);
        c.writer.clear();
        c.write_file("/f", &data, 0o644, true).unwrap();
        let open = Packet::new(FXP_OPEN)
            .u32(1)
            .str("/f")
            .u32(FXF_WRITE | FXF_CREAT | FXF_TRUNC | FXF_EXCL)
            .u32(ATTR_PERMISSIONS)
            .u32(0o644)
            .0;
        assert_eq!(&c.writer[4..4 + open.len()], &open[..]);
        let second = Packet::new(FXP_WRITE)
            .u32(3)
            .bytes(b"h")
            .u64(CHUNK as u64)
            .bytes(&[7u8; 10])
            .0;
        assert!(c.writer.windows(second.len()).any(|w| w == &second[..]));
    }

    /// Stopped after the first chunk, an exclusive write closes and removes the file it made.
    #[test]
    fn a_stopped_write_reports_progress_and_removes_its_file() {
        let data = vec![7u8; CHUNK as usize + 10];
        let mut c = client(&[
            Packet::new(FXP_HANDLE).u32(1).bytes(b"h").0,
            status_reply(2, status::OK, ""),
            status_reply(3, status::OK, ""),
            status_reply(4, status::OK, ""),
        ]);
        c.writer.clear();
        let mut seen = Vec::new();
        let err = c
            .write_file_with("/f", &data, 0o644, true, &mut |done| {
                seen.push(done);
                false
            })
            .unwrap_err();
        assert!(matches!(err, SftpError::Io(_)), "{err:?}");
        assert_eq!(seen, vec![CHUNK as u64]);
        let removed = Packet::new(FXP_REMOVE).u32(4).str("/f").0;
        assert!(c.writer.windows(removed.len()).any(|w| w == &removed[..]));
    }
}

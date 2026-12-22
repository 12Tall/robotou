//! Where a server lives: its folder (token, lock, and on Unix the socket) and the name clients
//! connect to. One per user per machine by default; tests make their own in a temporary folder.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use interprocess::local_socket::{prelude::*, ConnectOptions, Name, Stream};
use interprocess::ConnectWaitMode;

/// How long a connection waits for a busy server. Windows keeps a pipe's name while any of its
/// instances is open, even after the server has stopped listening: without a bound, a client
/// would wait there forever.
const CONNECT_WAIT: Duration = Duration::from_secs(5);

/// The folder of the user's server: `<data>/run`. `ROBOTOU_SERVER_DIR` overrides it.
pub fn default_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("ROBOTOU_SERVER_DIR") {
        return Some(PathBuf::from(dir));
    }
    robotou_core::config::data_dir().map(|data| data.join("run"))
}

/// How the folder of [`Place::beside`] begins.
const BESIDE: &str = "beside-";

/// A server's place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    dir: PathBuf,
}

impl Place {
    /// The user's server.
    pub fn user() -> io::Result<Place> {
        default_dir()
            .map(Place::at)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home folder"))
    }

    /// A server whose files are in `dir`.
    pub fn at(dir: impl Into<PathBuf>) -> Place {
        Place { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The place of a server beside an older one here. Named after what it can do, so servers that
    /// can do different things never meet there.
    pub fn beside(&self) -> Place {
        let can = fnv(&crate::proto::CAN.join(" "));
        Place::at(self.dir.join(format!("{BESIDE}{can:08x}")))
    }

    /// Remote workspaces share one sibling per protocol, including when capabilities change.
    pub(crate) fn protocol_sibling(&self) -> Place {
        Place::at(self.dir.join(format!("{BESIDE}v{}", crate::proto::VERSION)))
    }

    /// The places beside this one where a server runs, of whatever robotou.
    pub fn running_beside(&self) -> Vec<Place> {
        std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(BESIDE))
            .map(|e| Place::at(e.path()))
            .filter(crate::daemon::holds)
            .collect()
    }

    /// Where the jobs are: for a server beside another, with the other's, so both know them all.
    pub fn jobs_dir(&self) -> PathBuf {
        let beside = |name: &std::ffi::OsStr| name.to_string_lossy().starts_with(BESIDE);
        match self.dir.parent() {
            Some(main) if self.dir.file_name().is_some_and(beside) => main.join("jobs"),
            _ => self.dir.join("jobs"),
        }
    }

    /// The file holding the token every client must send.
    pub fn token_path(&self) -> PathBuf {
        self.dir.join("server.token")
    }

    /// The file the running server holds locked, so a second one does not start.
    pub fn lock_path(&self) -> PathBuf {
        self.dir.join("server.lock")
    }

    /// The Unix socket's path (Unix only).
    pub fn socket_path(&self) -> PathBuf {
        self.dir.join("server.sock")
    }

    /// The named pipe's name (Windows only): one per folder, so two places never meet.
    pub fn pipe_name(&self) -> String {
        format!("robotou-server-{:08x}", fnv(&self.dir.to_string_lossy()))
    }

    /// The name clients connect to and the server listens on.
    pub fn name(&self) -> io::Result<Name<'static>> {
        #[cfg(unix)]
        {
            use interprocess::local_socket::GenericFilePath;
            self.socket_path()
                .to_fs_name::<GenericFilePath>()
                .map(|n| n.into_owned())
        }
        #[cfg(not(unix))]
        {
            use interprocess::local_socket::GenericNamespaced;
            self.pipe_name()
                .to_ns_name::<GenericNamespaced>()
                .map(|n| n.into_owned())
        }
    }

    /// Connects to the server here, waiting at most a few seconds for a busy one.
    pub fn connect(&self) -> io::Result<Stream> {
        ConnectOptions::new()
            .name(self.name()?)
            .wait_mode(ConnectWaitMode::Timeout(CONNECT_WAIT))
            .connect_sync()
    }

    /// Makes the folder, readable only by the user on Unix.
    pub fn create_dir(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    /// The token, as the server wrote it.
    pub fn read_token(&self) -> io::Result<String> {
        Ok(std::fs::read_to_string(self.token_path())?
            .trim()
            .to_string())
    }

    /// Writes a new random token, readable only by the user on Unix (on Windows the user's
    /// data folder is private already).
    pub fn write_new_token(&self) -> io::Result<String> {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let path = self.token_path();
        let temp = path.with_extension("token.tmp");
        {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            use std::io::Write as _;
            options.open(&temp)?.write_all(token.as_bytes())?;
        }
        std::fs::rename(&temp, &path)?;
        Ok(token)
    }
}

/// FNV-1a: stable across builds and machines.
fn fnv(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_keep_their_files_together_and_apart_from_others() {
        let a = Place::at("/tmp/a");
        assert_eq!(a.token_path(), Path::new("/tmp/a/server.token"));
        assert_eq!(a.socket_path(), Path::new("/tmp/a/server.sock"));
        assert_eq!(a.pipe_name(), Place::at("/tmp/a").pipe_name(), "stable");
        assert_ne!(a.pipe_name(), Place::at("/tmp/b").pipe_name());
    }

    #[test]
    fn a_new_token_is_random_hex_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place::at(dir.path().join("run"));
        place.create_dir().unwrap();
        let token = place.write_new_token().unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(place.read_token().unwrap(), token);
        assert_ne!(place.write_new_token().unwrap(), token);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(place.dir()), 0o700);
            assert_eq!(mode(&place.token_path()), 0o600);
        }
    }
}

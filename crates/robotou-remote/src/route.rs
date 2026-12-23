//! Linux workspace SSH. Only the TCP socket is opened here. OpenSSH receives
//! it over ProxyUseFdpass and remains responsible for the whole SSH session.
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, IoSlice};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime};

use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags};
use nix::sys::socket::{
    self, sockopt, AddressFamily, ControlMessage, MsgFlags, SockFlag, SockType, SockaddrStorage,
};
use robotou_core::session::{atomic_write, AtomicWrite};
use robotou_core::t;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::{OpenSsh, SshError};

mod monitor;
pub use monitor::Measurement;
mod workspace;
pub use workspace::Workspace;

const REQUEST: &str = "ROBOTOU_SSH_ROUTE_V1";
const POLICY: &str = "interfaces.json";

fn valid(name: &str) -> bool {
    (1..=15).contains(&name.len())
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

fn valid_selection(names: &[String]) -> bool {
    let mut seen = std::collections::HashSet::new();
    names.iter().all(|name| valid(name) && seen.insert(name))
}

fn read_policy(root: &Path) -> io::Result<Vec<String>> {
    let text = match fs::read(root.join(POLICY)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    let choices: Vec<String> = serde_json::from_slice(&text)?;
    if !valid_selection(&choices) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(choices)
}

fn root() -> io::Result<PathBuf> {
    robotou_core::config::data_dir()
        .map(|d| d.join("ssh-routes-v1"))
        .ok_or_else(|| io::Error::other(t!("No data directory for SSH network settings")))
}

pub fn selected() -> io::Result<Vec<String>> {
    read_policy(&root()?)
}

/// An explicit empty selection means system-only, as in earlier releases.
/// A new installation or a reset to automatic has no client override.
pub fn automatic() -> io::Result<bool> {
    Ok(!root()?.join(POLICY).try_exists()?)
}

pub fn reset_automatic() -> io::Result<()> {
    match fs::remove_file(root()?.join(POLICY)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

pub fn save(names: &[String]) -> io::Result<()> {
    if !valid_selection(names) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    atomic_write(
        &root()?.join(POLICY),
        &serde_json::to_vec(names)?,
        AtomicWrite::Replace,
    )
}

/// Includes selected interfaces that have disappeared, so a missing VPN
/// remains selected and can be explicitly removed.
pub fn interfaces(selected: &[String]) -> Vec<(String, bool)> {
    let mut names: Vec<_> = selected.iter().filter(|s| valid(s)).cloned().collect();
    for entry in fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
    {
        if let Ok(name) = entry.file_name().into_string() {
            if valid(&name) && name != "lo" {
                names.push(name);
            }
        }
    }
    names.sort();
    names.dedup();
    names
        .into_iter()
        .map(|name| {
            let state =
                fs::read_to_string(Path::new("/sys/class/net").join(&name).join("operstate"));
            let up = state.is_ok_and(|s| matches!(s.trim(), "up" | "unknown"));
            (name, up)
        })
        .collect()
}

/// Best-effort display label. Unknown devices can still be selected by name.
pub fn interface_kind(name: &str) -> &'static str {
    if !valid(name) {
        return "";
    }
    let dir = Path::new("/sys/class/net").join(name);
    if dir.join("wireless").exists() || dir.join("phy80211").exists() {
        return "Wi-Fi";
    }
    let ty = fs::read_to_string(dir.join("type")).unwrap_or_default();
    if dir.join("tun_flags").exists() || ty.trim() == "65534" {
        "VPN / tunnel"
    } else if ty.trim() == "1" && dir.join("device").exists() {
        "Ethernet"
    } else {
        ""
    }
}

#[derive(Serialize, Deserialize)]
struct Request {
    host: String,
    port: u16,
    family: String,
    timeout: u64,
    names: Vec<String>,
    root: PathBuf,
    lease: Option<PathBuf>,
}

#[derive(Default, Serialize, Deserialize)]
struct History {
    millis: u64,
    failures: u32,
}

impl History {
    fn score(&self, count: u64) -> u64 {
        // A recent failure outweighs latency. One busy workspace adds
        // 100 ms so comparable connections spread across available links.
        let latency = if self.millis == 0 {
            50
        } else {
            self.millis.min(3000)
        };
        latency + count.min(100) * 100 + u64::from(self.failures.min(5)) * 4000
    }

    fn load(path: &Path) -> Self {
        let read = || {
            let age = SystemTime::now()
                .duration_since(fs::metadata(path).ok()?.modified().ok()?)
                .ok()?;
            if age > Duration::from_secs(600) {
                return None;
            }
            serde_json::from_slice(&fs::read(path).ok()?).ok()
        };
        read().unwrap_or_default()
    }
}

fn active(root: &Path) -> Vec<String> {
    fs::read_dir(root.join("active"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let f = File::open(entry.path()).ok()?;
            if !matches!(f.try_lock(), Err(TryLockError::WouldBlock)) {
                return None;
            }
            fs::read_to_string(entry.path())
                .ok()
                .filter(|name| valid(name))
        })
        .collect()
}

pub(crate) fn configure(
    ssh: &OpenSsh,
    destination: &str,
    args: &[String],
    command: &mut Command,
    cancel: &AtomicBool,
    track: bool,
) -> Result<Option<NamedTempFile>, SshError> {
    let Some(cache) = ssh.workspace_cache.as_ref() else {
        return Ok(None);
    };
    let root = cache.with_file_name("ssh-routes-v1");
    let failed = |_| SshError::Unreachable(t!("Cannot apply SSH network settings"));
    let names =
        workspace::effective(&root, ssh.workspace_route.as_ref(), destination).map_err(failed)?;
    if names.is_empty() {
        return Ok(None);
    }
    let config = crate::address::effective(ssh, destination, Duration::from_secs(2), cancel)
        .ok_or_else(|| SshError::Unreachable(t!("Cannot verify the SSH route")))?;
    let get = |key: &str| {
        config
            .lines()
            .filter_map(|line| line.split_once(' '))
            .find_map(|(k, v)| (k == key).then_some(v.trim()))
    };
    if ["proxyjump", "proxycommand", "bindaddress", "bindinterface"]
        .iter()
        .any(|key| get(key).is_some_and(|v| v != "none" && v != "*"))
    {
        return Err(SshError::Unreachable(t!(
            "SSH proxy or binding conflicts with the selected interfaces"
        )));
    }
    let option = |prefix: &str| {
        args.iter()
            .take_while(|s| s.as_str() != "--")
            .find_map(|arg| arg.strip_prefix(prefix))
    };
    let bad = || SshError::Unreachable(t!("Cannot verify the SSH route"));
    let host = option("HostName=")
        .or_else(|| get("hostname"))
        .ok_or_else(bad)?;
    let port = get("port").and_then(|p| p.parse().ok()).ok_or_else(bad)?;
    let family = if args.first().is_some_and(|a| a == "-6") {
        "inet6"
    } else {
        get("addressfamily").ok_or_else(bad)?
    };
    let timeout = option("ConnectTimeout=")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(10);
    let lease = if track {
        let dir = root.join("active");
        fs::create_dir_all(&dir).map_err(failed)?;
        let file = NamedTempFile::new_in(dir).map_err(failed)?;
        file.as_file().try_lock().map_err(|_| bad())?;
        Some(file)
    } else {
        None
    };
    let req = Request {
        host: host.into(),
        port,
        family: family.into(),
        timeout,
        root,
        names,
        lease: lease.as_ref().map(|file| file.path().to_owned()),
    };
    // No host, interface or path interpolation in the shell command. Disable
    // mux reuse, which could otherwise borrow a connection on another NIC.
    command
        .env(REQUEST, serde_json::to_string(&req).map_err(|_| bad())?)
        .env("ROBOTOU_SSH_EXE", std::env::current_exe().map_err(failed)?)
        .args([
            "-o",
            "ControlPath=none",
            "-o",
            "ControlMaster=no",
            "-o",
            "ProxyUseFdpass=yes",
            "-o",
            r#"ProxyCommand="$ROBOTOU_SSH_EXE" __ssh_route_v1"#,
        ]);
    Ok(lease)
}

fn dial(name: &str, address: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    if !valid(name) || timeout.is_zero() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let family = if address.is_ipv6() {
        AddressFamily::Inet6
    } else {
        AddressFamily::Inet
    };
    let socket = socket::socket(
        family,
        SockType::Stream,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    socket::setsockopt(&socket, sockopt::BindToDevice, &OsString::from(name))?;
    match socket::connect(socket.as_raw_fd(), &SockaddrStorage::from(address)) {
        Ok(()) => {}
        Err(Errno::EINPROGRESS) => {
            let mut fds = [PollFd::new(socket.as_fd(), PollFlags::POLLOUT)];
            if poll(&mut fds, timeout.as_millis().clamp(1, 60000) as u16)? == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        Err(error) => return Err(error.into()),
    }
    let stream = TcpStream::from(socket);
    if let Some(err) = stream.take_error()? {
        return Err(err);
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// The endpoint OpenSSH actually dialed, kept in memory only. This can be a
/// learned IPv6 address, not the name the user typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint(String, u16);

impl Endpoint {
    fn history(&self, dir: &Path, name: &str) -> PathBuf {
        let key = format!("{}\0{}\0{name}", self.0, self.1);
        dir.join(format!("{:x}.json", Sha256::digest(key)))
    }
}

pub(crate) fn endpoint(command: &Command) -> Option<Endpoint> {
    let (_, value) = command.get_envs().find(|(name, _)| *name == REQUEST)?;
    let req: Request = serde_json::from_slice(value?.as_encoded_bytes()).ok()?;
    Some(Endpoint(req.host, req.port))
}

#[derive(Debug)]
pub struct Interface {
    pub name: String,
    pub online: bool,
    pub kind: &'static str,
    pub connections: usize,
    pub millis: u64,
    pub failures: u32,
}

/// Called on opening or refreshing the picker, never in the draw loop.
pub fn inspect(names: &[String], endpoint: Option<&Endpoint>) -> io::Result<Vec<Interface>> {
    let dir = root()?;
    let live = active(&dir);
    Ok(interfaces(names)
        .into_iter()
        .map(|(name, online)| {
            let history = endpoint
                .map(|e| History::load(&e.history(&dir, &name)))
                .unwrap_or_default();
            Interface {
                kind: interface_kind(&name),
                connections: live.iter().filter(|s| **s == name).count(),
                millis: history.millis,
                failures: history.failures,
                name,
                online,
            }
        })
        .collect())
}

impl Request {
    fn connect(&self) -> io::Result<TcpStream> {
        let addresses: Vec<_> = (self.host.as_str(), self.port)
            .to_socket_addrs()?
            .filter(|ip| match self.family.as_str() {
                "inet6" => ip.is_ipv6(),
                "inet" => ip.is_ipv4(),
                "any" => true,
                _ => false,
            })
            .collect();
        if addresses.is_empty() {
            return Err(io::ErrorKind::AddrNotAvailable.into());
        }
        let active = active(&self.root);
        let endpoint = Endpoint(self.host.clone(), self.port);
        let mut routes: Vec<_> = self
            .names
            .iter()
            .map(|name| {
                let path = endpoint.history(&self.root, name);
                let history = History::load(&path);
                let count = active.iter().filter(|n| *n == name).count() as u64;
                (history.score(count), name, path, history)
            })
            .collect();
        routes.sort_by_key(|r| r.0);
        let end = Instant::now() + Duration::from_secs(self.timeout.clamp(1, 60));
        let mut remaining = routes.len();
        for (_, name, path, mut history) in routes {
            let start = Instant::now();
            let budget = end.saturating_duration_since(start) / remaining as u32;
            remaining -= 1;
            if let Some(lease) = &self.lease {
                fs::write(lease, name)?;
            }
            for (i, address) in addresses.iter().enumerate() {
                let timeout = budget.saturating_sub(start.elapsed()) / (addresses.len() - i) as u32;
                if let Ok(stream) = dial(name, *address, timeout) {
                    let ms = start.elapsed().as_millis().max(1) as u64;
                    history.millis = if history.millis == 0 {
                        ms
                    } else {
                        (history.millis.min(60000) * 3 + ms) / 4
                    };
                    history.failures = 0;
                    let _ =
                        atomic_write(&path, &serde_json::to_vec(&history)?, AtomicWrite::Replace);
                    return Ok(stream);
                }
            }
            history.failures = history.failures.saturating_add(1);
            let _ = atomic_write(&path, &serde_json::to_vec(&history)?, AtomicWrite::Replace);
        }
        Err(io::ErrorKind::NetworkUnreachable.into())
    }
}

/// Invoked by OpenSSH. Pass the bound socket back, then exit immediately.
pub fn helper() -> io::Result<()> {
    let req: Request =
        serde_json::from_str(&std::env::var(REQUEST).map_err(|_| io::ErrorKind::InvalidInput)?)?;
    if req.root != root()?
        || !valid_selection(&req.names)
        || req.lease.as_ref().is_some_and(|file| {
            file.parent() != Some(req.root.join("active").as_path())
                || !file.symlink_metadata().is_ok_and(|meta| meta.is_file())
        })
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let stream = req.connect()?;
    let fds = [stream.as_raw_fd()];
    socket::sendmsg::<()>(
        io::stdout().as_raw_fd(),
        &[IoSlice::new(&[0])],
        &[ControlMessage::ScmRights(&fds)],
        MsgFlags::empty(),
        None,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SshOptions;

    #[test]
    fn scoring_accounts_for_load_latency_and_recent_failures() {
        let mut fast = History {
            millis: 20,
            failures: 0,
        };
        let slow = History {
            millis: 90,
            failures: 0,
        };
        assert!(fast.score(0) < slow.score(0));
        assert!(fast.score(1) > slow.score(0));
        fast.failures = 1;
        assert!(fast.score(0) > slow.score(2));
        let mut file = NamedTempFile::new().unwrap();
        serde_json::to_writer(&mut file, &fast).unwrap();
        assert_eq!(History::load(file.path()).failures, 1);
        file.as_file()
            .set_modified(SystemTime::now() - Duration::from_secs(610))
            .unwrap();
        assert_eq!(History::load(file.path()).failures, 0);
    }

    #[test]
    fn only_live_lease_owners_count_toward_load() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("active");
        fs::create_dir(&dir).unwrap();
        let lease = NamedTempFile::new_in(&dir).unwrap();
        lease.as_file().try_lock().unwrap();
        fs::write(lease.path(), "wlan0").unwrap();
        fs::write(dir.join("stale"), "vpn0").unwrap();
        assert_eq!(active(root.path()), ["wlan0"]);
        drop(lease);
        assert!(active(root.path()).is_empty());
    }

    #[test]
    fn invalid_or_duplicate_selections_never_become_system_routes() {
        let root = tempfile::tempdir().unwrap();
        assert!(read_policy(root.path()).unwrap().is_empty());
        for text in [r#"["../etc"]"#, r#"[""]"#, r#"["vpn0","vpn0"]"#, "{"] {
            fs::write(root.path().join(POLICY), text).unwrap();
            assert!(read_policy(root.path()).is_err());
        }
        assert!(interfaces(&["gone-test0".into()]).contains(&("gone-test0".into(), false)));
    }

    #[test]
    fn tcp_socket_is_bound_and_a_missing_device_never_uses_the_default() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let timeout = Duration::from_secs(1);
        assert!(dial("missing-test0", addr, timeout).is_err());
        let stream = dial("lo", addr, timeout).unwrap();
        let name = socket::getsockopt(&stream, sockopt::BindToDevice).unwrap();
        assert_eq!(
            name.as_encoded_bytes()
                .strip_suffix(&[0])
                .unwrap_or(name.as_encoded_bytes()),
            b"lo"
        );
        let err = crate::ssh::classify(
            "robotou-route-unreachable\nConnection closed by UNKNOWN port 65535",
        );
        assert!(crate::address::can_fallback(&err));
    }

    #[test]
    fn workspace_route_respects_alias_family_port_and_conflicting_options() {
        if Command::new("ssh").arg("-V").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ssh-routes-v1");
        fs::create_dir(&root).unwrap();
        fs::write(root.join(POLICY), r#"["vpn0","wlan0"]"#).unwrap();
        let config = dir.path().join("config");
        let mut ssh = OpenSsh::new(SshOptions {
            config_file: Some(config.clone()),
            ..Default::default()
        });
        ssh.workspace_cache = Some(dir.path().join("cache"));
        let run = |setting| {
            fs::write(
                &config,
                format!("Host dev\n HostName 192.0.2.5\n Port 2222\n {setting}\n"),
            )
            .unwrap();
            ssh.sftp_command("dev")
        };
        for setting in [
            "ProxyJump gateway",
            "ProxyCommand false",
            "BindInterface eth0",
            "BindAddress 127.0.0.1",
        ] {
            assert!(run(setting).is_err(), "{setting}");
        }
        let command = run("AddressFamily inet").unwrap();
        let (_, value) = command.get_envs().find(|(k, _)| *k == REQUEST).unwrap();
        let request: Request = serde_json::from_slice(value.unwrap().as_encoded_bytes()).unwrap();
        assert_eq!(request.host, "192.0.2.5");
        assert_eq!(request.port, 2222);
        assert_eq!(request.family, "inet");
        assert_eq!(request.names, ["vpn0", "wlan0"]);
        assert!(command.get_args().any(|arg| arg == "ControlPath=none"));
    }
}

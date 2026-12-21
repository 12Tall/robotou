//! Read-only USB checks on an existing, authenticated server link. A probe is
//! confined to its original transport, even when the workspace reconnects.
use crate::{Connection, ConnectionState, HostLink};
use robotou_server::client::{ChannelEvent, Client};
use robotou_server::proto::{Op, Signal, CAN_USB_PROBE};
use robotou_usb::{
    HelperReply, HelperRole, HELPER_PROTOCOL, MAX_CONTROL_FRAME, MAX_DATA_FRAME,
    MAX_LEASES_PER_SESSION,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Weak,
};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(4);

mod channel;
pub use channel::UsbDataChannel;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ProbeStatus {
    #[default]
    Offline,
    Checking,
    Unsupported,
    Upgrade,
    Lost,
    Failed,
    Tools {
        sudo: bool,
        usbip: bool,
        modprobe: bool,
    },
}

struct Pin {
    link: Weak<HostLink>,
    client: Client,
    generation: u64,
}

impl Pin {
    fn current(&self) -> bool {
        self.link
            .upgrade()
            .is_some_and(|link| link.pin_current(&self.client, self.generation))
    }

    fn matches(&self, connection: Option<&Connection>) -> bool {
        connection.and_then(Connection::link).is_some_and(|link| {
            self.link.ptr_eq(&Arc::downgrade(&link))
                && link.pin_current(&self.client, self.generation)
        })
    }
}

/// Fixed unprivileged helper on exactly the link inspected by the user.
#[derive(Clone)]
pub struct ShareTarget {
    pin: Arc<Pin>,
    path: String,
    pub destination: String,
}

impl ShareTarget {
    pub fn matches(&self, connection: Option<&Connection>) -> bool {
        self.pin.matches(connection)
    }

    pub fn current(&self) -> bool {
        self.pin.current()
    }

    pub fn start(&self, serial: bool) -> std::io::Result<robotou_server::client::Process> {
        if !self.current() {
            return Err(std::io::ErrorKind::NotConnected.into());
        }
        let role = if serial {
            "__usb-serial-v1"
        } else {
            "__usb-drive-v1"
        };
        self.pin
            .client
            .spawn(&[self.path.clone(), role.into()], "/", &Default::default())
    }
}

struct Slot(Arc<AtomicBool>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Default)]
pub struct UsbProbe {
    pin: Option<Arc<Pin>>,
    status: ProbeStatus,
    pending: Option<mpsc::Receiver<ProbeStatus>>,
    deadline: Option<Instant>,
}

impl UsbProbe {
    pub fn share_target(&self, connection: &Connection) -> Option<ShareTarget> {
        let pin = self.pin.as_ref()?;
        if !matches!(self.status, ProbeStatus::Tools { .. }) || !pin.matches(Some(connection)) {
            return None;
        }
        let ConnectionState::Connected(caps) = connection.state() else {
            return None;
        };
        let path = caps.server.as_ref().filter(|p| valid_binary(p))?.clone();
        Some(ShareTarget {
            pin: pin.clone(),
            path,
            destination: connection.destination().into(),
        })
    }

    pub fn status(&self) -> ProbeStatus {
        self.status
    }

    pub fn start(connection: Option<&Connection>) -> Self {
        let Some(connection) = connection else {
            return Self::default();
        };
        let ConnectionState::Connected(caps) = connection.state() else {
            return Self::default();
        };
        let Some(link) = connection.link() else {
            return Self::default();
        };
        Self::on_link(&link, caps.server.as_deref())
    }

    fn on_link(link: &Arc<HostLink>, server: Option<&str>) -> Self {
        let Some((client, generation)) = link.pin_connected() else {
            return Self::default();
        };
        let pin = Arc::new(Pin {
            client,
            generation,
            link: Arc::downgrade(link),
        });
        let mut probe = Self {
            pin: Some(pin.clone()),
            status: ProbeStatus::Upgrade,
            ..Self::default()
        };
        if !cfg!(target_os = "linux")
            || pin
                .client
                .welcome()
                .info
                .as_ref()
                .is_some_and(|info| info.os != "linux")
        {
            probe.status = ProbeStatus::Unsupported;
            return probe;
        }
        if !pin.client.can(CAN_USB_PROBE) || pin.client.welcome().info.is_none() {
            return probe;
        }
        let Some(path) = server.filter(|s| valid_binary(s)) else {
            return probe;
        };
        probe.status = ProbeStatus::Failed;
        // A missing Spawn reply must not let repeated refreshes pile up workers.
        if link.usb_probe_busy.swap(true, Ordering::AcqRel) {
            return probe;
        }
        let slot = Slot(link.usb_probe_busy.clone());
        let deadline = Instant::now() + TIMEOUT;
        let path = path.to_owned();
        let (tx, rx) = mpsc::channel();
        if std::thread::Builder::new()
            .name("usb-ssh-probe".into())
            .spawn(move || {
                let result = run_probe(&pin, path, deadline);
                drop(slot);
                let _ = tx.send(result);
            })
            .is_ok()
        {
            probe.pending = Some(rx);
            probe.deadline = Some(deadline);
            probe.status = ProbeStatus::Checking;
        }
        probe
    }

    pub fn poll(&mut self, connection: Option<&Connection>) -> bool {
        if self
            .pin
            .as_ref()
            .is_some_and(|pin| !pin.matches(connection))
        {
            *self = Self {
                status: ProbeStatus::Lost,
                ..Self::default()
            };
            return true;
        }
        self.receive()
    }

    fn receive(&mut self) -> bool {
        let Some(rx) = self.pending.as_ref() else {
            return false;
        };
        self.status = match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) if self.deadline.is_some_and(|d| Instant::now() < d) => {
                return false
            }
            Ok(status) if self.pin.as_ref().is_some_and(|p| p.current()) => status,
            _ => ProbeStatus::Failed,
        };
        self.pending = None;
        true
    }
}

fn valid_binary(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 4096
        && !path.chars().any(char::is_control)
        && path.ends_with("/robotou")
        && !path.split('/').any(|s| matches!(s, "." | ".."))
}

fn run_probe(pin: &Arc<Pin>, path: String, deadline: Instant) -> ProbeStatus {
    let active = || Arc::strong_count(pin) > 1 && pin.current() && Instant::now() < deadline;
    if !active() {
        return ProbeStatus::Lost;
    }
    let Ok(process) = pin
        .client
        .spawn(&[path, "__usb-probe".into()], "/", &Default::default())
    else {
        return ProbeStatus::Failed;
    };
    let mut stdout = Vec::new();
    // Probe stdout and stderr are separate flow-controlled channels. The
    // server closes stderr before reporting the exit code. Never log its bytes.
    let mut errors_closed = false;
    let mut exited = false;
    while active() {
        if !errors_closed {
            match process.stderr.recv_timeout_uncredited(Duration::ZERO) {
                Ok(Some(ChannelEvent::Closed(end))) if end.error.is_none() => errors_closed = true,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                _ => break,
            }
        }
        if exited && errors_closed {
            return decode(&stdout);
        }
        match process
            .channel
            .recv_timeout_uncredited(Duration::from_millis(25))
        {
            Ok(Some(ChannelEvent::Data(data)))
                if !data.is_empty() && data.len() <= MAX_CONTROL_FRAME - stdout.len() =>
            {
                stdout.extend_from_slice(&data);
                if process.channel.confirm(data.len()).is_err() {
                    break;
                }
            }
            Ok(Some(ChannelEvent::Closed(end))) if end.code == Some(0) && end.error.is_none() => {
                exited = true
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            _ => break,
        }
    }
    if !exited {
        let _ = pin.client.notify(Op::Signal {
            channel: process.channel.id(),
            signal: Signal::Kill,
        });
    }
    ProbeStatus::Failed
}

fn decode(bytes: &[u8]) -> ProbeStatus {
    let Ok(HelperReply::Capabilities(caps)) = serde_json::from_slice(bytes) else {
        return ProbeStatus::Failed;
    };
    if caps.protocol != HELPER_PROTOCOL
        || caps.os != "linux"
        || caps.max_leases as usize != MAX_LEASES_PER_SESSION
        || caps.max_control_frame as usize != MAX_CONTROL_FRAME
        || caps.max_data_frame as usize != MAX_DATA_FRAME
        || !caps.roles.contains(&HelperRole::Import)
        || caps.roles.len() > 3
    {
        return ProbeStatus::Upgrade;
    }
    ProbeStatus::Tools {
        sudo: caps.sudo_available,
        usbip: caps.usbip_available,
        modprobe: caps.modprobe_available,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_usb::HelperCapabilities;

    fn reply() -> Vec<u8> {
        let mut caps = HelperCapabilities::current(vec![HelperRole::Import]);
        caps.os = "linux".into();
        caps.usbip_available = true;
        serde_json::to_vec(&HelperReply::Capabilities(caps)).unwrap()
    }

    #[test]
    fn usb_only_accepts_the_expected_helper_and_reply() {
        for path in [
            "robotou",
            "/bin/sh",
            "/tmp/../bin/robotou",
            "/etc/robotou\n",
            "./robotou",
        ] {
            assert!(!valid_binary(path));
        }
        assert!(valid_binary("/home/user with spaces/bin/robotou"));
        assert!(matches!(
            decode(&reply()),
            ProbeStatus::Tools { usbip: true, .. }
        ));
        assert_eq!(decode(b"malformed"), ProbeStatus::Failed);
        let mut incompatible: serde_json::Value = serde_json::from_slice(&reply()).unwrap();
        incompatible["protocol"] = serde_json::json!(HELPER_PROTOCOL + 1);
        assert_eq!(
            decode(&serde_json::to_vec(&incompatible).unwrap()),
            ProbeStatus::Upgrade
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn usb_probe_reuses_one_server_link_and_never_replays_after_loss() {
        use crate::server_files::{tests::Server, Link};
        use robotou_server::Place;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicUsize;
        let tmp = tempfile::tempdir().unwrap();
        let place = Place::at(tmp.path().join("run"));
        let server = Server::start(&place);
        let calls = Arc::new(AtomicUsize::new(0));
        let link = Arc::new(HostLink::new({
            let calls = calls.clone();
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                Client::connect(&place).map(Link::client)
            }
        }));
        let bin = tmp.path().join("robotou");
        std::fs::write(&bin,format!("#!/bin/sh\n[ \"$#\" = 1 ] && [ \"$1\" = __usb-probe ] && [ \"$PWD\" = / ] || exit 1\necho '{}'\n",String::from_utf8(reply()).unwrap())).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let start = || UsbProbe::on_link(&link, bin.to_str());
        assert_eq!(start().status(), ProbeStatus::Offline);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let (client, _) = link.client().unwrap();
        let mut probe = start();
        assert_eq!(probe.status(), ProbeStatus::Checking);
        while !probe.receive() {
            std::thread::sleep(Duration::from_millis(4));
        }
        assert_eq!(probe.status(), decode(&reply()));
        let pin = probe.pin.as_ref().unwrap().clone();
        assert_eq!(pin.client.connection_id(), client.connection_id());
        assert!(client.info().is_ok());
        assert!(probe.poll(None));
        assert_eq!(probe.status(), ProbeStatus::Lost);
        for script in ["echo bad >&2", "head -c 8192 /dev/zero", "exit 2"] {
            std::fs::write(&bin, format!("#!/bin/sh\n{script}\n")).unwrap();
            let mut probe = start();
            while !probe.receive() {
                std::thread::sleep(Duration::from_millis(4));
            }
            assert_eq!(probe.status(), ProbeStatus::Failed);
            assert!(client.info().is_ok());
        }
        drop(server);
        let until = Instant::now() + TIMEOUT;
        while pin.current() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(start().status(), ProbeStatus::Offline);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

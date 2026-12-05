//! `remote server install` / `remote server remove` (M7.6-4): puts robotou's terminal server on
//! the connected host, or takes it away, only when the user asks, and asks a second time before
//! doing it. The binary is the newest nightly for the host's platform, checked against the
//! release's SHA-256 here and again on the host (see `robotou_remote::deploy`).

use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use robotou_core::t;
use robotou_remote::{deploy, Capabilities, ConnectionState, OpenSsh, Sftp, Transport};

use crate::app::App;

/// How long a first `remote server install` / `remove` waits for the second one.
const CONFIRM_WITHIN: Duration = Duration::from_secs(30);

/// What an install needs: the host and its platform.
#[derive(Debug, Clone)]
pub struct InstallJob {
    pub destination: String,
    pub home: String,
    pub target: &'static str,
    /// A Windows host: `robotou.exe` and `cmd` lines.
    pub windows: bool,
}

/// Installs the server for `job`; the installed path. The real one downloads the nightly and
/// uploads it; tests set a fake.
pub type InstallServer =
    fn(&InstallJob, &Arc<dyn Transport>, &OpenSsh, &AtomicBool) -> Result<String, String>;

/// The newest nightly for the host, checked, then [`deploy::install`] over SFTP.
pub fn install_from_release(
    job: &InstallJob,
    transport: &Arc<dyn Transport>,
    ssh: &OpenSsh,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let release = crate::update::latest_for(job.target).map_err(|e| format!("{e:#}"))?;
    let (binary, digest) =
        crate::update::binary_for_host(&release).map_err(|e| format!("{e:#}"))?;
    let destination = job.destination.clone();
    let ssh = ssh.clone();
    deploy::install(
        transport.as_ref(),
        move || Sftp::spawn(ssh.sftp_command(&destination)?),
        &job.destination,
        &job.home,
        job.windows,
        &binary,
        &digest,
        cancel,
    )
    .map(|path| format!("{path} ({})", release.short()))
}

/// What the server commands keep between calls.
pub struct ServerDeploy {
    pub install: InstallServer,
    /// A first `install` or `remove` for a host, waiting for the second.
    armed: Option<(&'static str, String, Instant)>,
    /// The install or removal running now, and its host.
    running: Option<(String, Receiver<Result<String, String>>)>,
    /// Hosts told already that they have no server.
    hinted: Vec<String>,
}

impl Default for ServerDeploy {
    fn default() -> Self {
        ServerDeploy {
            install: if cfg!(test) {
                // A test never downloads or reaches a host by accident.
                |_, _, _, _| Err("this test did not set ServerDeploy::install".into())
            } else {
                install_from_release
            },
            armed: None,
            running: None,
            hinted: Vec::new(),
        }
    }
}

impl ServerDeploy {
    /// Whether `action` on `destination` was asked once already, recently: the second time
    /// confirms it. Otherwise the request is remembered for the next call.
    fn confirmed(&mut self, action: &'static str, destination: &str) -> bool {
        let again = self.armed.as_ref().is_some_and(|(a, d, at)| {
            *a == action && d == destination && at.elapsed() < CONFIRM_WITHIN
        });
        self.armed = (!again).then(|| (action, destination.to_string(), Instant::now()));
        again
    }
}

impl App {
    /// The connected host and its capabilities.
    fn connected_host(&self) -> Result<(String, Capabilities), String> {
        match self.remote.connection.as_ref() {
            Some(conn) => match conn.state() {
                ConnectionState::Connected(caps) => {
                    Ok((conn.destination().to_string(), caps.clone()))
                }
                _ => Err(t!("not connected to the host; ssh status says why")),
            },
            None => Err(t!("not connected to a host: ssh connect <host>")),
        }
    }

    /// `remote server install`: the first time says what it would do; the second, within 30
    /// seconds, does it in the background.
    pub(crate) fn remote_server_install(&mut self) {
        let (destination, caps) = match self.connected_host() {
            Ok(host) => host,
            Err(why) => return self.notify(why),
        };
        if self.remote.deploy.running.is_some() {
            return self.notify(t!(
                "the robotou server is being installed or removed already"
            ));
        }
        if let Some(path) = &caps.server {
            return self.notify(t!(
                "{destination} has a robotou server already: {path}",
                destination,
                path
            ));
        }
        let Some(target) = deploy::target_for(&caps) else {
            return self.notify(t!(
                "no robotou build is published for {os} {arch}; install robotou on {destination} yourself",
                os = caps.os,
                arch = caps.arch,
                destination
            ));
        };
        let path = deploy::reported_path(&caps.home, caps.is_windows());
        if !self.remote.deploy.confirmed("install", &destination) {
            return self.notify(t!(
                "remote server install downloads the newest robotou for {target}, checks its SHA-256 and uploads it to {path} on {destination} (about 10 MB, no root): run it again to confirm",
                target,
                path,
                destination
            ));
        }
        let job = InstallJob {
            destination: destination.clone(),
            home: caps.home.clone(),
            target,
            windows: caps.is_windows(),
        };
        let install = self.remote.deploy.install;
        let transport = Arc::clone(&self.remote.transport);
        let ssh = self.remote.ssh.clone();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let result = install(&job, &transport, &ssh, &AtomicBool::new(false));
            let _ = tx.send(result.map(|path| t!("installed the robotou server: {path}", path)));
        });
        self.remote.deploy.running = Some((destination.clone(), rx));
        self.notify(t!(
            "installing the robotou server on {destination}…",
            destination
        ));
    }

    /// `remote server remove`: stops the host's server (its terminals end) and removes what
    /// `install` put there, after a second call confirms it.
    pub(crate) fn remote_server_remove(&mut self) {
        let (destination, caps) = match self.connected_host() {
            Ok(host) => host,
            Err(why) => return self.notify(why),
        };
        if self.remote.deploy.running.is_some() {
            return self.notify(t!(
                "the robotou server is being installed or removed already"
            ));
        }
        let path = deploy::reported_path(&caps.home, caps.is_windows());
        if caps.server.as_deref() != Some(path.as_str()) {
            return self.notify(t!(
                "robotou did not install a server on {destination} ({path} is not there)",
                destination,
                path
            ));
        }
        if !self.remote.deploy.confirmed("remove", &destination) {
            return self.notify(t!(
                "remote server remove stops the robotou server on {destination}, ending the terminals it keeps, and deletes {path}: run it again to confirm",
                destination,
                path
            ));
        }
        let transport = Arc::clone(&self.remote.transport);
        let line = deploy::uninstall_command(&caps.home, caps.is_windows());
        let (tx, rx) = channel();
        {
            let destination = destination.clone();
            std::thread::spawn(move || {
                let out = transport.run(
                    &destination,
                    &line,
                    Duration::from_secs(60),
                    &AtomicBool::new(false),
                );
                let result = match out {
                    Ok(out) if out.status == Some(0) => Ok(t!(
                        "removed the robotou server from {destination}",
                        destination
                    )),
                    Ok(out) => Err(out.stderr.trim().to_string()),
                    Err(e) => Err(e.to_string()),
                };
                let _ = tx.send(result);
            });
        }
        self.remote.deploy.running = Some((destination.clone(), rx));
        self.notify(t!(
            "removing the robotou server from {destination}…",
            destination
        ));
    }

    /// Reports a finished install or removal, and probes the host again so the new state shows.
    /// Tells a host without a server, once, that one can be installed. True when something
    /// changed.
    pub(crate) fn poll_server_deploy(&mut self) -> bool {
        let mut changed = false;
        let finished = self
            .remote
            .deploy
            .running
            .as_ref()
            .and_then(|(destination, rx)| rx.try_recv().ok().map(|r| (destination.clone(), r)));
        if let Some((destination, result)) = finished {
            self.remote.deploy.running = None;
            match result {
                Ok(message) => self.notify(message),
                Err(why) => self.notify(t!(
                    "the robotou server on {destination}: {why}",
                    destination,
                    why
                )),
            }
            if let Some(conn) = self.remote.connection.as_mut() {
                if conn.destination() == destination {
                    conn.connect();
                }
            }
            changed = true;
        }
        if let Ok((destination, caps)) = self.connected_host() {
            let offer = caps.server.is_none()
                && caps.tmux.is_none()
                && deploy::target_for(&caps).is_some()
                && !self.remote.deploy.hinted.contains(&destination);
            if offer {
                self.remote.deploy.hinted.push(destination.clone());
                self.notify(t!(
                    "{destination} has no tmux or robotou server, so its terminals end when the connection drops: remote server install puts the server there",
                    destination
                ));
                changed = true;
            }
        }
        changed
    }
}

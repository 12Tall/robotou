//! `remote server install` / `remote server remove` (M7.6-4): puts robotou's server on the
//! connected host, or takes it away, only when the user asks, and asks a second time before
//! doing it. A remote workspace needs the server (M8-6): a host without one, or with one of
//! another protocol, is told so, and `install` there installs or upgrades it (an upgrade stops
//! the server running, whose terminals end; kept jobs go on). The binary is the newest nightly for the host's platform, checked against the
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

/// How long opening a workspace waits for the check of the host's server; then it opens anyway.
const CHECK_WAIT: Duration = Duration::from_secs(10);

/// The newest nightly's commit for a platform, and its short form. The real one asks GitHub;
/// tests set a fake.
pub type LatestNightly = fn(&'static str) -> Result<(String, String), String>;

/// What the host's server says: the commit it was built from (`None`: a local build, or an older
/// server that does not say) and how many terminals it runs. Tests set fakes.
pub type HostCommit = fn(&robotou_remote::HostLink) -> Option<String>;
pub type HostTerminals = fn(&robotou_remote::HostLink) -> Option<usize>;

fn host_commit(link: &robotou_remote::HostLink) -> Option<String> {
    link.client().ok()?.0.welcome().commit.clone()
}

fn host_terminals(link: &robotou_remote::HostLink) -> Option<usize> {
    link.client()
        .ok()?
        .0
        .list()
        .ok()
        .map(|sessions| sessions.len())
}

fn latest_from_release(target: &'static str) -> Result<(String, String), String> {
    let release = crate::update::latest_for(target).map_err(|e| format!("{e:#}"))?;
    Ok((release.commit.clone(), release.short().to_string()))
}

/// What the check after connecting found: the host's server is older than the newest nightly
/// (`short`), and runs `terminals` terminals that an update would end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewerServer {
    pub short: String,
    pub terminals: usize,
}

/// What an install needs: the host and its platform.
#[derive(Debug, Clone)]
pub struct InstallJob {
    pub destination: String,
    pub home: String,
    pub target: &'static str,
    /// A Windows host: `robotou.exe` and `cmd` lines.
    pub windows: bool,
    /// Replacing a server that runs: it is stopped once the new one is in place.
    pub upgrade: bool,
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

/// Stops the server running on `job`'s host with the robotou just installed there (which
/// stops an older one too).
fn stop_server(job: &InstallJob, transport: &dyn Transport) -> Result<(), String> {
    let path = deploy::install_path(&job.home, job.windows);
    let line = if job.windows {
        robotou_remote::windows::cmd_call(&path, &["server", "stop"])
    } else {
        robotou_remote::quote::sh_command(&[&path, "server", "stop"])
    };
    let out = transport
        .run(
            &job.destination,
            &line,
            Duration::from_secs(60),
            &AtomicBool::new(false),
        )
        .map_err(|e| e.to_string())?;
    match out.status {
        Some(0) => Ok(()),
        _ => Err(t!(
            "installed, but the old server did not stop: {why}",
            why = out.stderr.trim()
        )),
    }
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
    /// What to open once the connected host has its server: it was asked for before.
    pub(crate) open_after: Option<crate::remote::PendingOpen>,
    /// `[update] server`: after connecting, update an older server on the host (when it runs no
    /// terminals; else offer it).
    pub auto: bool,
    pub latest: LatestNightly,
    pub host_commit: HostCommit,
    pub host_terminals: HostTerminals,
    /// Hosts whose server was checked in this run.
    checked: Vec<String>,
    /// The check running now: its host, its answer (`None`: nothing to do) and when it began.
    checking: Option<(String, Receiver<Option<NewerServer>>, Instant)>,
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
            open_after: None,
            // A test checks only when it asks to (and sets `latest`).
            auto: !cfg!(test),
            latest: if cfg!(test) {
                |_| Err("this test did not set ServerDeploy::latest".into())
            } else {
                latest_from_release
            },
            host_commit,
            host_terminals,
            checked: Vec::new(),
            checking: None,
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
    /// Before a workspace opens on a newly connected host, once per host and run: whether its
    /// server is older than the newest nightly. True while the check runs (the opening waits for
    /// it, at most [`CHECK_WAIT`]). A server built locally (no commit) is left alone.
    pub(crate) fn server_check_holds_open(&mut self) -> bool {
        if self.remote.deploy.checking.is_some() {
            return true;
        }
        let Some(conn) = self.remote.connection.as_ref() else {
            return false;
        };
        let ConnectionState::Connected(caps) = conn.state() else {
            return false;
        };
        let destination = conn.destination().to_string();
        let deploy = &mut self.remote.deploy;
        if !deploy.auto || deploy.running.is_some() || deploy.checked.contains(&destination) {
            return false;
        }
        deploy.checked.push(destination.clone());
        let (Some(target), Some(link)) = (deploy::target_for(caps), conn.link()) else {
            return false;
        };
        let (latest, commit_of, terminals_of) =
            (deploy.latest, deploy.host_commit, deploy.host_terminals);
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let check = || {
                let host = commit_of(&link)?;
                let (newest, short) = latest(target).ok()?;
                if newest == host {
                    return None;
                }
                let terminals = terminals_of(&link)?;
                Some(NewerServer { short, terminals })
            };
            let _ = tx.send(check());
        });
        deploy.checking = Some((destination, rx, Instant::now()));
        true
    }

    /// The check's answer: an idle server is updated (the workspace opens after), a busy one is
    /// offered; else, or when it takes too long, the workspace opens as it is. True when
    /// something changed.
    fn poll_server_check(&mut self) -> bool {
        let Some((destination, rx, since)) = self.remote.deploy.checking.as_ref() else {
            return false;
        };
        let answer = match rx.try_recv() {
            Ok(answer) => answer,
            Err(std::sync::mpsc::TryRecvError::Empty) if since.elapsed() < CHECK_WAIT => {
                return false
            }
            Err(_) => None,
        };
        let destination = destination.clone();
        self.remote.deploy.checking = None;
        match answer {
            Some(NewerServer {
                short,
                terminals: 0,
            }) => {
                self.notify(t!(
                    "updating the robotou server on {destination} to the newest build ({short})…",
                    destination,
                    short
                ));
                // It reopens once the new server answers.
                self.remote.deploy.open_after = self.remote.pending_open.take();
                self.remote_server_install(Some(&destination));
            }
            Some(NewerServer { short, terminals }) => self.notify(t!(
                "a newer robotou server ({short}) is out for {destination}; it runs {terminals} terminals, so it was not updated: remote server install updates it (they end)",
                short,
                destination,
                terminals
            )),
            None => {}
        }
        true
    }

    /// The connected host and its capabilities (with a server or not).
    fn connected_host(&self) -> Result<(String, Capabilities), String> {
        match self.remote.connection.as_ref() {
            Some(conn) => match conn.state() {
                ConnectionState::Connected(caps)
                | ConnectionState::NoServer(caps)
                | ConnectionState::OldServer { caps, .. } => {
                    Ok((conn.destination().to_string(), caps.clone()))
                }
                _ => Err(t!("not connected to the host; ssh status says why")),
            },
            None => Err(t!("not connected to a host: ssh connect <host>")),
        }
    }

    /// `pending` cannot open: its host has no robotou server, or one too old. Asks whether to put
    /// it there, and keeps `pending` to open after.
    pub(crate) fn offer_server(&mut self, pending: crate::remote::PendingOpen) {
        self.remote.deploy.open_after = Some(pending);
        let Some(conn) = self.remote.connection.as_ref() else {
            return;
        };
        let (caps, old) = match conn.state() {
            ConnectionState::NoServer(caps) => (caps, false),
            ConnectionState::OldServer { caps, .. } => (caps, true),
            _ => return,
        };
        // With something else open, the messages on the status line say it.
        if deploy::target_for(caps).is_none()
            || self.remote.deploy.running.is_some()
            || !matches!(self.mode, crate::modes::Mode::Normal)
        {
            return;
        }
        let destination = conn.destination().to_string();
        let path = deploy::reported_path(&caps.home, caps.is_windows());
        let (question, install) = if old {
            (
                t!(
                    "The robotou server on {destination} is too old",
                    destination
                ),
                t!("Upgrade it and open the folder (its terminals end, kept jobs go on)"),
            )
        } else {
            (
                t!("{destination} needs robotou's server", destination),
                t!(
                    "Install it and open the folder (about 10 MB, to {path})",
                    path
                ),
            )
        };
        let item = |label: String, command: String| robotou_core::MenuItem {
            key: String::new(),
            label,
            command: command.as_str().into(),
        };
        let mut menu = crate::context_menu::ContextMenu {
            items: vec![
                item(install, format!("remote.server_install {destination}")),
                item(t!("Not now"), String::new()),
            ],
            // It opens by itself: an Enter meant for something else must not install.
            selected: 1,
            question: Some(question),
            ..Default::default()
        };
        let area = menu.area(self.screen);
        menu.at = (
            self.screen.x + self.screen.width.saturating_sub(area.width) / 2,
            self.screen.y + self.screen.height.saturating_sub(area.height) / 3,
        );
        self.mode = crate::modes::Mode::Context(menu);
    }

    /// `remote server install`: the first time says what it would do; the second, within 30
    /// seconds, does it in the background. `agreed` names the host for which the question of
    /// [`App::offer_server`] was answered: that is not asked again.
    pub(crate) fn remote_server_install(&mut self, agreed: Option<&str>) {
        let (destination, caps) = match self.connected_host() {
            Ok(host) => host,
            Err(why) => return self.notify(why),
        };
        if self.remote.deploy.running.is_some() {
            return self.notify(t!(
                "the robotou server is being installed or removed already"
            ));
        }
        let upgrade = caps.server.is_some();
        let Some(target) = deploy::target_for(&caps) else {
            return self.notify(t!(
                "no robotou build is published for {os} {arch}; install robotou on {destination} yourself",
                os = caps.os,
                arch = caps.arch,
                destination
            ));
        };
        let path = deploy::reported_path(&caps.home, caps.is_windows());
        if agreed != Some(destination.as_str())
            && !self.remote.deploy.confirmed("install", &destination)
        {
            return self.notify(if upgrade {
                t!(
                    "remote server install upgrades the robotou server on {destination}: it downloads the newest robotou for {target}, checks its SHA-256, uploads it to {path} and stops the server running, whose terminals end (kept jobs go on): run it again to confirm",
                    destination,
                    target,
                    path
                )
            } else {
                t!(
                    "remote server install downloads the newest robotou for {target}, checks its SHA-256 and uploads it to {path} on {destination} (about 10 MB, no root): run it again to confirm",
                    target,
                    path,
                    destination
                )
            });
        }
        let job = InstallJob {
            destination: destination.clone(),
            home: caps.home.clone(),
            target,
            windows: caps.is_windows(),
            upgrade,
        };
        let install = self.remote.deploy.install;
        let transport = Arc::clone(&self.remote.transport);
        let ssh = self.remote.ssh.clone();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let result = robotou_remote::askpass::may_ask(|| {
                install(&job, &transport, &ssh, &AtomicBool::new(false)).and_then(|path| {
                    if job.upgrade {
                        // The server running is the old one: stopped, the next connection starts
                        // the new one.
                        stop_server(&job, transport.as_ref())?;
                        Ok(t!("upgraded the robotou server: {path}", path))
                    } else {
                        Ok(t!("installed the robotou server: {path}", path))
                    }
                })
            });
            let _ = tx.send(result);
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
                let out = robotou_remote::askpass::may_ask(|| {
                    transport.run(
                        &destination,
                        &line,
                        Duration::from_secs(60),
                        &AtomicBool::new(false),
                    )
                });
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
        let mut changed = self.poll_server_check();
        let finished = self
            .remote
            .deploy
            .running
            .as_ref()
            .and_then(|(destination, rx)| rx.try_recv().ok().map(|r| (destination.clone(), r)));
        if let Some((destination, result)) = finished {
            self.remote.deploy.running = None;
            let installed = result.is_ok();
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
                    if installed {
                        self.remote.pending_open = self.remote.deploy.open_after.take();
                    }
                }
            }
            changed = true;
        }
        let needs = self
            .remote
            .connection
            .as_ref()
            .and_then(|conn| match conn.state() {
                ConnectionState::NoServer(caps) => {
                    Some((conn.destination().to_string(), caps, false))
                }
                ConnectionState::OldServer { caps, .. } => {
                    Some((conn.destination().to_string(), caps, true))
                }
                _ => None,
            });
        if let Some((destination, caps, old)) = needs {
            if !self.remote.deploy.hinted.contains(&destination) {
                self.remote.deploy.hinted.push(destination.clone());
                let text = match (deploy::target_for(caps), old) {
                    (None, _) => t!(
                        "{destination} needs robotou's server for a workspace, and no build is published for {os} {arch}: build robotou there and put it on the PATH or in ~/.robotou/bin",
                        destination,
                        os = caps.os,
                        arch = caps.arch
                    ),
                    (Some(_), false) => t!(
                        "{destination} has no robotou server, which a workspace there needs: remote server install puts it there",
                        destination
                    ),
                    (Some(_), true) => t!(
                        "the robotou server on {destination} is too old for this robotou: remote server install upgrades it",
                        destination
                    ),
                };
                self.notify(text);
                changed = true;
            }
        }
        changed
    }
}

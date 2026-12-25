//! `remote server install` / `remote server remove` (M7.6-4): puts robotou's server on the
//! connected host, or takes it away, only when the user asks, and asks a second time before
//! doing it. A remote workspace needs the server (M8-6): a host without one, or with one of
//! another protocol, is told so. An upgrade replaces the executable only. Existing
//! connections and their daemons stay alive. The platform release is checked against the
//! release’s SHA-256 before extraction (see `robotou_remote::deploy`).

mod lsp;

use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use robotou_core::t;
use robotou_remote::{deploy, Capabilities, ConnectionState, OpenSsh, Sftp, Transport};

use crate::app::App;
use robotou_core::jobs::{Job, Unit};

/// How long opening a workspace waits for the check of the host's server; then it opens anyway.
const CHECK_WAIT: Duration = Duration::from_secs(10);

/// The latest stable release's commit for a platform, and its short form. The real one asks GitHub;
/// tests set a fake.
pub type LatestRelease = fn(&'static str) -> Result<(String, String), String>;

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

/// What the check after connecting found: the host's server is older than the latest stable release
/// (`short`), and runs `terminals` active terminals.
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
    /// An existing installation, possibly serving other clients.
    pub upgrade: bool,
    /// A release archive copied here to install from, instead of downloading the newest build.
    pub archive: Option<std::path::PathBuf>,
    pub(crate) tools: Vec<lsp::Tool>,
}

/// Installs the server for `job`; the installed path. Tests set a fake.
/// `progress` shows how far it is, and is cancelled when the user stops it in the jobs list.
pub type InstallServer =
    fn(&InstallJob, &Arc<dyn Transport>, &OpenSsh, &Job) -> Result<String, String>;

/// Prefer a verified host download. Offline archives always use SFTP.
pub fn install_from_release(
    job: &InstallJob,
    transport: &Arc<dyn Transport>,
    ssh: &OpenSsh,
    progress: &Job,
) -> Result<String, String> {
    let (binary, digest, shown) = match &job.archive {
        Some(archive) => {
            progress.phase(t!("reading the archive"));
            let (binary, digest) =
                crate::update::binary_from_copy(archive, job.target, &mut |_| {})
                    .map_err(|e| format!("{e:#}"))?;
            let name = archive
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (binary, digest, name)
        }
        None => {
            progress.phase(t!("finding the newest build"));
            let release = crate::update::latest_for(job.target).map_err(|e| format!("{e:#}"))?;
            if progress.cancelled() {
                return Err(t!("stopped"));
            }
            progress.phase(t!("Downloading and verifying the server on the host"));
            let cancel = progress.cancel_flag();
            if let Some(path) = deploy::install_direct(
                transport.as_ref(),
                || Sftp::spawn(ssh.sftp_command(&job.destination)?),
                &job.destination,
                &job.home,
                job.windows,
                &release.url,
                &release.sha256,
                &cancel,
            )? {
                return Ok(format!("{path} ({})", release.short()));
            }
            if progress.cancelled() {
                return Err(t!("stopped"));
            }
            progress.phase(t!(
                "Host download failed. Downloading on the client for upload"
            ));
            let (binary, digest) =
                crate::update::binary_for_host_with(&release, &mut |done, total| {
                    progress.progress(done, total, Unit::Bytes);
                    !progress.cancelled()
                })
                .map_err(|e| format!("{e:#}"))?;
            (binary, digest, release.short().to_string())
        }
    };
    progress.phase(t!("Comparing server builds"));
    let mut amount = binary.len() as u64;
    let destination = job.destination.clone();
    let ssh = ssh.clone();
    let cancel = progress.cancel_flag();
    deploy::install_with(
        transport.as_ref(),
        move || Sftp::spawn(ssh.sftp_command(&destination)?),
        &job.destination,
        &job.home,
        job.windows,
        &binary,
        &digest,
        &cancel,
        &mut |done, size| {
            if done == 0 {
                amount = size;
                progress.phase(if size < binary.len() as u64 {
                    t!("Uploading changed blocks")
                } else {
                    t!("uploading")
                });
            }
            if done >= size {
                progress.phase(t!("checking it on the host"));
            } else {
                progress.progress(done, Some(size), Unit::Bytes);
            }
        },
    )
    .map(|path| {
        let mut result = format!("{path} ({shown})");
        if amount < binary.len() as u64 {
            result.push_str(" · ");
            result.push_str(&t!(
                "Incremental upload: {sent} of {total} bytes",
                sent = amount,
                total = binary.len()
            ));
        }
        result
    })
}

type DeployResult = Receiver<Result<String, String>>;

/// What the server commands keep between calls.
pub struct ServerDeploy {
    pub install: InstallServer,
    pub(crate) provision_lsp: fn(&InstallJob, &OpenSsh, &Job) -> String,
    /// Destination, whether this is a removal, and the job result.
    running: Option<(String, bool, DeployResult)>,
    /// Hosts told already that they have no server.
    hinted: Vec<String>,
    /// What to open once the connected host has its server: it was asked for before.
    pub(crate) open_after: Option<crate::remote::PendingOpen>,
    /// `[update] server`: after connecting, offer to update an older server on the host, update
    /// it (when it runs no terminals; else offer it), or leave it.
    pub auto: crate::update::ServerUpdates,
    pub latest: LatestRelease,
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
            provision_lsp: if cfg!(test) {
                |_, _, _| panic!("test must provide a fake LSP installer")
            } else {
                lsp::provision
            },
            running: None,
            hinted: Vec::new(),
            open_after: None,
            // A test checks only when it asks to (and sets `latest`).
            auto: if cfg!(test) {
                crate::update::ServerUpdates::Never
            } else {
                crate::update::ServerUpdates::Ask
            },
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

impl App {
    /// Before a workspace opens on a newly connected host, once per host and run: whether its
    /// server is older than the latest stable release. True while the check runs (the opening waits for
    /// it, at most [`CHECK_WAIT`]). A server built locally (no commit) is left alone.
    pub(crate) fn server_check_holds_open(&mut self) -> bool {
        if self.remote.deploy.checking.is_some() {
            return true;
        }
        let Some(destination) = self
            .remote
            .pending_open
            .as_ref()
            .map(|pending| pending.destination.as_str())
        else {
            return false;
        };
        let Some(conn) = self
            .remote
            .connection
            .as_ref()
            .filter(|connection| connection.destination() == destination)
        else {
            // A pending open is valid only for the connection to its own destination.
            return false;
        };
        let ConnectionState::Connected(caps) = conn.state() else {
            return false;
        };
        let destination = conn.destination().to_string();
        let deploy = &mut self.remote.deploy;
        if caps.server_updated
            || deploy.auto == crate::update::ServerUpdates::Never
            || deploy.running.is_some()
            || deploy.checked.contains(&destination)
        {
            return false;
        }
        deploy.checked.push(destination.clone());
        let (Some(target), Some(link)) = (deploy::target_for(caps), conn.link()) else {
            return false;
        };
        let installed = caps.installed.clone();
        let (latest, commit_of, terminals_of) =
            (deploy.latest, deploy.host_commit, deploy.host_terminals);
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let check = || {
                let host = commit_of(&link)?;
                let (newest, short) = latest(target).ok()?;
                if newest == host
                    || installed
                        .as_ref()
                        .is_some_and(|build| build.matches_commit(&newest))
                {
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
        let ask = self.remote.deploy.auto == crate::update::ServerUpdates::Ask;
        match answer {
            // Asked: the folder opens as it is, and the box offers the upgrade over it.
            Some(NewerServer { short, terminals }) if ask => {
                self.notify(if terminals == 0 {
                    t!(
                        "a newer robotou server ({short}) is out for {destination}",
                        short,
                        destination
                    )
                } else {
                    t!(
                        "a newer robotou server ({short}) is out for {destination}; it runs {terminals} terminals, which will keep running",
                        short,
                        destination,
                        terminals
                    )
                });
                self.remote_server_install(&[]);
            }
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
                self.remote_server_install(std::slice::from_ref(&destination));
            }
            Some(NewerServer { short, terminals }) => self.notify(t!(
                "a newer robotou server ({short}) is out for {destination}; it runs {terminals} terminals, so it was not updated: remote server install updates it without stopping them",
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
                t!("Upgrade and open the folder (existing sessions keep running)"),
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

    /// `remote server install [--from <archive> | --lsp rust,python]`. The ordinary
    /// offer and automatic update never opt in to downloading language tools.
    pub(crate) fn remote_server_install(&mut self, args: &[String]) {
        let (archive, languages, agreed) = match args {
            [] => (None, None, None),
            [flag] if flag == "--from" => return self.notify(t!("--from needs an archive")),
            [flag, file] if flag == "--from" => (Some(std::path::PathBuf::from(file)), None, None),
            [flag, list] if flag == "--lsp" => (None, Some(list.as_str()), None),
            [host] if !host.starts_with("--") => (None, None, Some(host.as_str())),
            _ => {
                return self.notify(t!(
                    "usage: remote server install [--from <archive> | --lsp rust,python]"
                ))
            }
        };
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
        if let Some(archive) = &archive {
            if !archive.is_file() {
                return self.notify(t!("no such file: {path}", path = archive.display()));
            }
        }
        let tools = match languages {
            Some(list) => match lsp::plan(&self.lsp, list, target) {
                Ok(tools) => tools,
                Err(why) => return self.notify(why),
            },
            None => Vec::new(),
        };
        let job = InstallJob {
            destination: destination.clone(),
            home: caps.home.clone(),
            target,
            windows: caps.is_windows(),
            upgrade,
            archive,
            tools,
        };
        if agreed != Some(destination.as_str()) {
            let mut items = vec![path];
            if !job.tools.is_empty() {
                let languages = lsp::names(&job.tools);
                items.push(t!("Download missing language servers for all your projects on {destination}: {languages}", destination, languages));
            }
            let source = match &job.archive {
                Some(archive) => t!(
                    "robotou takes the build for {target} from {archive} (checked against the SHA256SUMS beside it, when there is one)",
                    target,
                    archive = archive.display()
                ),
                None => t!(
                    "The host tries to download the latest {target} build from GitHub first. If that fails, the client uploads it. Both paths verify SHA-256",
                    target
                ),
            };
            return self.ask_then(robotou_core::Confirm {
                title: if upgrade {
                    t!("Upgrade the robotou server on {destination}?", destination)
                } else {
                    t!("Install the robotou server on {destination}?", destination)
                },
                message: if upgrade {
                    t!(
                        "{source}. Transfer changed blocks when possible. Existing sessions keep running. The new build takes effect on the next server start.",
                        source
                    )
                } else {
                    t!(
                        "{source}. No root access required.",
                        source
                    )
                },
                items,
                yes: if upgrade { t!("Upgrade") } else { t!("Install") },
                command: "remote.server_install".into(),
                args: Vec::new(),
            }, crate::confirm::Then::InstallServer(Box::new(job)));
        }
        self.start_server_install(job);
    }

    pub(crate) fn start_server_install(&mut self, job: InstallJob) {
        let (destination, caps) = match self.connected_host() {
            Ok(host) => host,
            Err(why) => return self.notify(why),
        };
        if destination != job.destination
            || caps.home != job.home
            || deploy::target_for(&caps) != Some(job.target)
            || caps.server.is_some() != job.upgrade
        {
            return self.notify(t!("Host changed. Run remote server install again."));
        }
        if self.remote.deploy.running.is_some() {
            return self.notify(t!(
                "the robotou server is being installed or removed already"
            ));
        }
        let install = self.remote.deploy.install;
        let provision_lsp = self.remote.deploy.provision_lsp;
        let transport = Arc::clone(&self.remote.transport);
        let ssh = self.remote.ssh.clone();
        let (tx, rx) = channel();
        let progress = Job::cancellable(if job.upgrade {
            t!("upgrading the robotou server on {destination}", destination)
        } else {
            t!(
                "installing the robotou server on {destination}",
                destination
            )
        });
        self.add_job(progress.watch());
        std::thread::spawn(move || {
            let result = robotou_remote::askpass::may_ask(|| {
                install(&job, &transport, &ssh, &progress).map(|path| {
                    let mut message = if job.upgrade {
                        t!(
                            "Server updated on disk: {path}. Existing sessions keep running.",
                            path
                        )
                    } else {
                        t!("installed the robotou server: {path}", path)
                    };
                    if !job.tools.is_empty() {
                        let summary = provision_lsp(&job, &ssh, &progress);
                        message = format!("{summary} · {message}");
                    }
                    message
                })
            });
            let _ = tx.send(result);
        });
        self.remote.deploy.running = Some((destination.clone(), false, rx));
        self.notify(t!(
            "installing the robotou server on {destination}…",
            destination
        ));
    }

    /// `remote server remove`: stops the host's server (its terminals end) and removes what
    /// `install` put there, once the user agrees in the confirm box.
    pub(crate) fn remote_server_remove(&mut self, agreed: Option<&str>) {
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
        if agreed != Some(destination.as_str()) {
            return self.ask(robotou_core::Confirm {
                title: t!("Remove the robotou server from {destination}?", destination),
                message: t!(
                    "The server stops, ending the terminals it keeps, and its file is deleted."
                ),
                items: vec![path],
                yes: t!("Remove"),
                command: "remote.server_remove".into(),
                args: vec![destination],
            });
        }
        let transport = Arc::clone(&self.remote.transport);
        let line = deploy::uninstall_command(&caps.home, caps.is_windows());
        let (tx, rx) = channel();
        let progress = Job::new(t!(
            "removing the robotou server from {destination}",
            destination
        ));
        self.add_job(progress.watch());
        {
            let destination = destination.clone();
            std::thread::spawn(move || {
                let _progress = progress;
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
        self.remote.deploy.running = Some((destination.clone(), true, rx));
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
        let finished =
            self.remote
                .deploy
                .running
                .as_ref()
                .and_then(|(destination, removing, rx)| {
                    rx.try_recv()
                        .ok()
                        .map(|r| (destination.clone(), *removing, r))
                });
        if let Some((destination, removing, result)) = finished {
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
                if conn.destination() == destination && installed {
                    // Replacing an established HostLink would also interrupt live channels.
                    if removing
                        || matches!(
                            conn.state(),
                            ConnectionState::NoServer(_) | ConnectionState::OldServer { .. }
                        )
                    {
                        conn.connect();
                    }
                    if !removing {
                        conn.mark_server_updated();
                        if let Some(pending) = self.remote.deploy.open_after.take() {
                            self.remote.pending_open = Some(pending);
                        }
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

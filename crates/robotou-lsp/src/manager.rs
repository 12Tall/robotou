//! The language-server manager, owned by the app. It starts one server per (language, project
//! root) on the first open of a file of that language, keeps the text of every open document (for
//! position conversion and full-text sync), routes calls to the right server, and turns server
//! messages into [`LspReply`] values that the app hands to the editors.
//!
//! Nothing here blocks on a server: calls and syncs write to the client's channel, and answers
//! arrive through the client's reader thread and are read in [`LspManager::poll`].

use std::borrow::Cow;
mod packages;
pub mod recommend;

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use robotou_core::t;
use robotou_core::{DocSync, FileEdits, LspCall, LspCallKind, LspRange, LspReply};
use serde_json::{json, Value};

use crate::client::{Client, ClientId, Incoming, PendingKind, RpcError};
use crate::config::{find_root, language_for_document, language_for_path, language_id, LspConfig};
use crate::convert::{apply_change, char_pos_to_wire, path_to_uri, uri_to_path, Encoding};
use crate::translate::{self, TextOf};

// A managed PowerShell server is a script, not an executable. Never pass
// a bare -File argument: PowerShell would search the project directory.
fn launch_server(
    spawn: &mut Spawner,
    powershell: bool,
    windows: bool,
    id: ClientId,
    argv: &[String],
    cwd: &Path,
    events: Sender<(ClientId, Incoming)>,
) -> io::Result<Client> {
    if !powershell {
        return spawn(id, argv, cwd, events);
    }
    let path = argv[0].as_bytes();
    let absolute = if windows {
        path.starts_with(br"\\")
            || matches!(path, [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
    } else {
        path.starts_with(b"/")
    };
    if !absolute {
        return Err(io::ErrorKind::NotFound.into());
    }
    let mut args = ["pwsh", "-NoLogo", "-NoProfile", "-NonInteractive", "-File"]
        .map(String::from)
        .to_vec();
    args.extend_from_slice(argv);
    spawn(id, &args, cwd, events).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            io::Error::other(t!("PowerShell 7 (pwsh) is required on the project host"))
        } else {
            err
        }
    })
}

/// How long a server gets to exit after `shutdown` and `exit` before it is killed.
pub const STOP_GRACE: Duration = Duration::from_secs(1);

/// Starts a client for a command, in a directory, reporting to the given channel.
pub type Spawner = Box<
    dyn FnMut(ClientId, &[String], &Path, Sender<(ClientId, Incoming)>) -> io::Result<Client>
        + Send,
>;

/// Installs one language on a remote host and returns its install root there.
pub type RemoteInstall = dyn Fn(&str, &AtomicBool) -> Result<String, String> + Send + Sync;
/// Finds a command on a remote host, optionally including robotou's private installation.
pub type RemoteResolve = dyn Fn(&str, &str, bool) -> io::Result<Option<String>> + Send + Sync;
/// Removes robotou's private installation from a remote host.
pub type RemoteUninstall = dyn Fn(&str) -> io::Result<()> + Send + Sync;

/// Operations for language servers installed on a remote host.
#[derive(Clone)]
pub struct RemoteInstaller {
    pub platform: crate::install::Platform,
    pub install: Arc<RemoteInstall>,
    pub resolve: Arc<RemoteResolve>,
    pub uninstall: Arc<RemoteUninstall>,
}

/// One answer to the missing-server question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallAnswer {
    Install,
    Always,
    Never,
}

/// Where a server is in its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerState {
    /// Started; waiting for the `initialize` answer.
    Starting,
    /// Initialized and taking requests.
    Running,
    /// Crashed, or failed to initialize. The text says why.
    Failed(String),
    /// Shut down on purpose.
    Stopped,
}

/// One server, for `lsp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogState {
    BuiltIn,
    /// The host predates the embedded service. The client handles open buffers.
    LocalBuffer,
    Running,
    Found,
    /// The host has not answered a lookup for this language in this workspace.
    Unchecked,
    Missing,
    Installing,
    Installed,
}

/// One server, for `lsp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatus {
    /// Language name, e.g. `rust`.
    pub language: String,
    /// Project root the server was started for.
    pub root: PathBuf,
    /// Current state.
    pub state: ServerState,
    /// The last error, if any.
    pub last_error: Option<String>,
}

type Key = (String, PathBuf);

fn remote_join(root: &str, relative: &Path, windows: bool) -> String {
    let separator = if windows { '\\' } else { '/' };
    let mut out = root.trim_end_matches(['/', '\\']).to_string();
    for part in relative.components() {
        if let std::path::Component::Normal(part) = part {
            out.push(separator);
            out.push_str(&part.to_string_lossy());
        }
    }
    out
}

/// An open document as the manager sees it.
struct Doc {
    key: Key,
    language_id: &'static str,
    text: String,
    version: u64,
    /// Last diagnostics the server published, as raw JSON (code actions need them).
    diagnostics: Vec<Value>,
}

/// One running (or failed) server.
struct Server {
    id: ClientId,
    client: Option<Client>,
    state: ServerState,
    encoding: Encoding,
    incremental: bool,
    /// Calls made before `initialize` answered. Documents need no queue: they are sent with their
    /// current text when the server is ready.
    queued: Vec<LspCall>,
    last_error: Option<String>,
}

/// The host was not reached, or its connection ended during the start (which ends the process
/// too): the server starts once the connection is back.
fn waits_for_connection(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionAborted
    )
}

/// A remotely spawned client. If nobody accepts it, stop it away from the UI thread.
struct SpawnedClient(Option<Client>);

impl SpawnedClient {
    fn take(mut self) -> Client {
        self.0.take().expect("spawned client")
    }
}

impl Drop for SpawnedClient {
    fn drop(&mut self) {
        if let Some(client) = self.0.take() {
            std::thread::spawn(move || client.stop(STOP_GRACE));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct InstallKey {
    server: &'static str,
    folder: String,
}

enum InstalledAt {
    Local(PathBuf),
    Remote(String),
}

struct Installation {
    cancel: Arc<AtomicBool>,
    /// Shown in the jobs list while it runs; ends when the installation is dropped.
    _job: robotou_core::jobs::Job,
    answer: Receiver<Result<InstalledAt, String>>,
    languages: HashSet<String>,
    platform: crate::install::Platform,
}

struct SpawnResult {
    id: ClientId,
    local_buffer: bool,
    key: Key,
    name: String,
    recovery: u64,
    result: io::Result<SpawnedClient>,
}

/// The language servers of one workspace.
pub struct LspManager {
    config: LspConfig,
    workspace: PathBuf,
    spawner: Arc<Mutex<Spawner>>,
    events_tx: Sender<(ClientId, Incoming)>,
    events_rx: Receiver<(ClientId, Incoming)>,
    spawns_tx: Sender<SpawnResult>,
    spawns_rx: Receiver<SpawnResult>,
    next_client: ClientId,
    servers: HashMap<Key, Server>,
    client_keys: HashMap<ClientId, Key>,
    docs: HashMap<PathBuf, Doc>,
    /// Servers (language and root) that could not be started this session; reported once.
    unavailable: HashSet<Key>,
    /// Languages already offered this session, so opening another file cannot ask twice.
    install_asked: HashSet<String>,
    /// Even under the `always` policy, a workspace switch must commit before installing.
    automatic_installs: HashSet<Key>,
    /// One background installation per destination, shared by languages using one package.
    installing: HashMap<InstallKey, Installation>,
    removing: HashMap<InstallKey, packages::Removal>,
    lookup: Option<packages::Lookup>,
    /// Jobs started since [`LspManager::take_jobs`] was last called.
    new_jobs: Vec<robotou_core::jobs::JobWatch>,
    /// Only observations from this host, never local PATH or local installations.
    remote_states: HashMap<String, CatalogState>,
    /// Remote servers waiting for the host connection before another start is tried.
    deferred: HashSet<Key>,
    /// The latest connection recovery notification.
    remote_recovery: u64,
    install_epoch: u64,
    /// The root of a remote workspace's cache and how its servers start (on the host): files
    /// under it belong to that root and its servers.
    remote: Option<(PathBuf, Arc<Mutex<Spawner>>, Option<RemoteInstaller>)>,
    out: Vec<LspReply>,
}

impl LspManager {
    /// A manager without servers.
    pub fn none() -> LspManager {
        let refuse: Spawner = Box::new(|_, _, _, _| Err(io::Error::other("no language servers")));
        LspManager::with_spawner(LspConfig::none(), PathBuf::from("."), refuse)
    }

    /// A manager that starts servers as children, for tests.
    #[cfg(any(test, feature = "testing"))]
    pub fn new(config: LspConfig, workspace: PathBuf) -> LspManager {
        LspManager::with_spawner(config, workspace, Box::new(Client::spawn))
    }

    /// A manager that starts servers with `spawner`. `workspace` is the fallback project root.
    pub fn with_spawner(config: LspConfig, workspace: PathBuf, spawner: Spawner) -> LspManager {
        let (events_tx, events_rx) = channel();
        let (spawns_tx, spawns_rx) = channel();
        LspManager {
            config,
            workspace,
            spawner: Arc::new(Mutex::new(spawner)),
            events_tx,
            events_rx,
            spawns_tx,
            spawns_rx,
            next_client: 1,
            servers: HashMap::new(),
            client_keys: HashMap::new(),
            docs: HashMap::new(),
            unavailable: HashSet::new(),
            install_asked: HashSet::new(),
            automatic_installs: HashSet::new(),
            installing: HashMap::new(),
            removing: HashMap::new(),
            lookup: None,
            new_jobs: Vec::new(),
            remote_states: HashMap::new(),
            deferred: HashSet::new(),
            remote_recovery: 0,
            install_epoch: 0,
            remote: None,
            out: Vec::new(),
        }
    }

    /// The `(language, root)` server a file would use, or `None` for files of no known language.
    pub fn key_for_path(&self, path: &Path) -> Option<(String, PathBuf)> {
        let path = self.absolute(path);
        if let Some(doc) = self.docs.get(&path) {
            return Some(doc.key.clone());
        }
        let language = language_for_path(&path)?;
        Some((language.to_string(), self.root_of(&path, language)))
    }

    /// The detected language of an open file, or path-only detection before it is opened.
    pub fn language_for_path(&self, path: &Path) -> Option<&str> {
        let path = self.absolute(path);
        self.docs
            .get(&path)
            .map(|doc| doc.key.0.as_str())
            .or_else(|| language_for_path(&path))
    }

    pub fn local_buffer_only(&self, language: &str) -> bool {
        self.remote_states.get(language) == Some(&CatalogState::LocalBuffer)
    }

    pub fn enabled(&self, language: &str) -> bool {
        self.config.server(language).is_some()
    }

    /// Applies a document change from the editor, and forwards it to the server if it is ready.
    pub fn sync(&mut self, sync: DocSync) {
        match sync {
            DocSync::Open {
                path,
                version,
                text,
                ..
            } => self.open(path, version, text),
            DocSync::Change {
                path,
                version,
                changes,
            } => self.change(path, version, changes),
            DocSync::Save { path } => self.save(path),
            DocSync::Close { path } => self.close(path),
        }
    }

    /// Asks a server something about a document. Answers come out of [`LspManager::poll`].
    pub fn call(&mut self, mut call: LspCall) {
        call.path = self.absolute(&call.path);
        let Some(key) = self.docs.get(&call.path).map(|doc| doc.key.clone()) else {
            return;
        };
        match self.servers.get(&key).map(|server| server.state.clone()) {
            Some(ServerState::Starting) => {
                if let Some(server) = self.servers.get_mut(&key) {
                    server.queued.push(call);
                }
            }
            Some(ServerState::Running) => self.send_call(call),
            _ => {}
        }
    }

    /// The installations started since the last call, for the jobs list.
    pub fn take_jobs(&mut self) -> Vec<robotou_core::jobs::JobWatch> {
        std::mem::take(&mut self.new_jobs)
    }

    /// Reads all available replies without waiting.
    pub fn poll(&mut self) -> Vec<LspReply> {
        self.poll_with_install_target(true)
    }

    /// A pending workspace open may replace this host. Keep polling clients but defer
    /// automatic installs until the app knows which workspace will remain active.
    pub fn poll_with_install_target(&mut self, ready: bool) -> Vec<LspReply> {
        self.poll_packages();
        self.poll_installations();
        while let Ok(result) = self.spawns_rx.try_recv() {
            self.finish_remote_spawn(result);
        }
        while let Ok((client_id, incoming)) = self.events_rx.try_recv() {
            self.handle(client_id, incoming);
        }
        if ready {
            for key in std::mem::take(&mut self.automatic_installs) {
                if self.unavailable.contains(&key) && self.docs.values().any(|doc| doc.key == key) {
                    self.install(&key.0);
                }
            }
        }
        std::mem::take(&mut self.out)
    }

    /// Answers a missing-server question and starts the chosen installation.
    pub fn answer_install(&mut self, language: &str, answer: InstallAnswer) {
        match answer {
            InstallAnswer::Install => self.install(language),
            InstallAnswer::Always => {
                self.config
                    .set_install_policy(crate::config::InstallPolicy::Always);
                self.install(language);
            }
            InstallAnswer::Never => {
                self.config.disable_install(language);
            }
        }
    }

    /// Validate an explicit request, including one made before opening a host folder.
    pub fn install_plan(
        &self,
        language: &str,
        platform: &crate::install::Platform,
    ) -> Result<(crate::install::InstallSpec, &str), String> {
        if self.config.built_in(language) && self.enabled(language) {
            return Err(t!(
                "JX is built in. Open a .jx file and type JSON. to see suggestions."
            ));
        }
        let server = self
            .config
            .server(language)
            .ok_or_else(|| t!("no language server for {language}", language))?;
        if server.command_overridden {
            return Err(t!(
                "the {language} server command is set by the user",
                language
            ));
        }
        let spec = crate::install::spec(language)
            .copied()
            .ok_or_else(|| t!("no installer is known for {language}", language))?;
        if let crate::install::InstallMethod::Manual(reason) = spec.method {
            return Err(crate::install::manual_note(reason));
        }
        if matches!(spec.method, crate::install::InstallMethod::Release)
            && crate::install::release_asset(&spec, platform).is_none()
        {
            return Err(crate::install::unsupported_note(&spec, platform));
        }
        Ok((spec, &server.command[0]))
    }

    /// Installs one default server in the background. Languages sharing one destination join it.
    pub fn install(&mut self, language: &str) {
        let remote = match &self.remote {
            Some((_, _, None)) => {
                self.out.push(LspReply::Error {
                    message: t!("no connection to the host's robotou server"),
                });
                return;
            }
            Some((_, _, installer)) => installer.clone(),
            None => None,
        };
        let platform = remote
            .as_ref()
            .map_or_else(crate::install::Platform::current, |remote| {
                remote.platform.clone()
            });
        let spec = match self.install_plan(language, &platform) {
            Ok((spec, _)) => spec,
            Err(message) => {
                self.out.push(LspReply::Error { message });
                return;
            }
        };
        let key = InstallKey::from(&spec);
        if self.removing.contains_key(&key) {
            self.out.push(LspReply::Error {
                message: t!("Package operation in progress"),
            });
            return;
        }
        self.lookup = None;
        if let Some(installation) = self.installing.get_mut(&key) {
            installation.languages.insert(language.to_string());
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let installed_platform = platform.clone();
        let (tx, rx) = channel();
        let language_owned = language.to_string();
        if let Some(remote) = remote {
            let worker_language = language_owned.clone();
            std::thread::spawn(move || {
                let result =
                    (remote.install)(&worker_language, &worker_cancel).map(InstalledAt::Remote);
                let _ = tx.send(result);
            });
        } else {
            let Ok(data) = crate::install::host_root() else {
                self.out.push(LspReply::Error {
                    message: t!("no data folder for language servers"),
                });
                return;
            };
            std::thread::spawn(move || {
                let result = crate::install::install(&data, &spec, &platform, &worker_cancel)
                    .map(InstalledAt::Local)
                    .map_err(|error| error.to_string());
                let _ = tx.send(result);
            });
        }
        let job = robotou_core::jobs::Job::with_cancel(
            t!(
                "installing the {language} server",
                language = language_owned
            ),
            Arc::clone(&cancel),
        );
        self.new_jobs.push(job.watch());
        self.installing.insert(
            key,
            Installation {
                _job: job,
                cancel,
                answer: rx,
                languages: HashSet::from([language_owned.clone()]),
                platform: installed_platform,
            },
        );
        self.out.push(LspReply::Status {
            message: t!(
                "installing the {language} server…",
                language = language_owned
            ),
        });
    }

    /// Cancels the installation serving `language`.
    pub fn cancel_install(&mut self, language: &str) {
        if let Some(install) =
            crate::install::spec(language).and_then(|s| self.installing.get(&s.into()))
        {
            install.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Removes robotou's copy of a server where this workspace runs. PATH is never touched.
    pub fn uninstall(&mut self, language: &str) -> io::Result<()> {
        self.prepare_uninstall(language)?;
        let spec = crate::install::spec(language).ok_or_else(|| {
            io::Error::other(t!("no installer is known for {language}", language))
        })?;
        if let Some((_, _, installer)) = &self.remote {
            let remote = installer.as_ref().ok_or_else(|| {
                io::Error::other(t!("no connection to the host's robotou server"))
            })?;
            (remote.uninstall)(language)?;
            self.forget_package(&spec.into());
            return Ok(());
        }
        crate::install::uninstall(spec)
    }

    fn poll_installations(&mut self) {
        let finished: Vec<(InstallKey, Result<InstalledAt, String>)> = self
            .installing
            .iter()
            .filter_map(|(key, install)| {
                install
                    .answer
                    .try_recv()
                    .ok()
                    .map(|answer| (key.clone(), answer))
            })
            .collect();
        for (install_key, result) in finished {
            let Some(installation) = self.installing.remove(&install_key) else {
                continue;
            };
            let platform = installation.platform;
            let mut languages: Vec<String> = installation.languages.into_iter().collect();
            languages.sort();
            match result {
                Ok(location) => {
                    for language in &languages {
                        let Some(spec) = crate::install::spec(language) else {
                            continue;
                        };
                        let path = match &location {
                            InstalledAt::Local(root) => root
                                .join(crate::install::executable_relative(
                                    spec,
                                    &crate::install::Platform::current(),
                                ))
                                .to_string_lossy()
                                .into_owned(),
                            InstalledAt::Remote(root) => remote_join(
                                root,
                                &crate::install::executable_relative(spec, &platform),
                                platform.windows(),
                            ),
                        };
                        if matches!(location, InstalledAt::Remote(_)) {
                            for alias in crate::install::shared_languages(spec) {
                                if self
                                    .config
                                    .server(alias)
                                    .is_some_and(|s| !s.command_overridden)
                                {
                                    self.remote_states
                                        .insert(alias.to_owned(), CatalogState::Installed);
                                }
                            }
                        }
                        self.out.push(LspReply::Status {
                            message: t!(
                                "installed the {language} server in {path}",
                                language,
                                path
                            ),
                        });
                    }
                    let keys: Vec<Key> = self
                        .docs
                        .values()
                        .filter(|doc| {
                            languages.contains(&doc.key.0)
                                && self.is_remote_key(&doc.key) == self.remote.is_some()
                        })
                        .map(|doc| doc.key.clone())
                        .collect();
                    for key in keys {
                        self.unavailable.remove(&key);
                        if !self.servers.contains_key(&key) {
                            self.start(&key);
                        }
                    }
                }
                Err(error) => {
                    for language in languages {
                        self.out.push(LspReply::Error {
                            message: t!(
                                "could not install the {language} server: {error}",
                                language,
                                error
                            ),
                        });
                    }
                }
            }
        }
    }

    /// Every configured language and the state of its default server.
    pub fn catalog(&self) -> Vec<(String, Vec<String>, CatalogState)> {
        let root = if self.remote.is_none() {
            crate::install::host_root().ok()
        } else {
            None
        };
        self.catalog_in(root.as_deref())
    }

    /// [`Self::catalog`], with servers installed by robotou looked for under `data`.
    pub(crate) fn catalog_in(
        &self,
        data: Option<&Path>,
    ) -> Vec<(String, Vec<String>, CatalogState)> {
        self.catalog_states(data, true)
    }

    /// Package presence is independent of a running process.
    pub fn packages(&self) -> Vec<(String, Vec<String>, CatalogState)> {
        let data = self
            .remote
            .is_none()
            .then(crate::install::host_root)
            .and_then(Result::ok);
        self.catalog_states(data.as_deref(), false)
    }

    fn catalog_states(
        &self,
        data: Option<&Path>,
        show_running: bool,
    ) -> Vec<(String, Vec<String>, CatalogState)> {
        self.config
            .languages()
            .map(|(language, command)| {
                let state = if self.package_installing(language) {
                    CatalogState::Installing
                } else if self.local_buffer_only(language) {
                    CatalogState::LocalBuffer
                } else if show_running && self.package_running(language) {
                    CatalogState::Running
                } else if self.remote.is_some() {
                    self.remote_states
                        .get(language)
                        .cloned()
                        .unwrap_or(CatalogState::Unchecked)
                } else if self.config.built_in(language) || self.missing_legacy_jx(language) {
                    CatalogState::BuiltIn
                } else if data.is_some_and(|data| {
                    crate::install::spec(language).is_some_and(|spec| {
                        crate::install::managed_executable(data, spec)
                            .ok()
                            .flatten()
                            .is_some()
                    })
                }) {
                    CatalogState::Installed
                } else if command
                    .first()
                    .is_some_and(|program| crate::install::on_path(program.as_ref()).is_some())
                {
                    CatalogState::Found
                } else {
                    CatalogState::Missing
                };
                (language.to_string(), command.to_vec(), state)
            })
            .collect()
    }

    fn missing_legacy_jx(&self, language: &str) -> bool {
        self.config.legacy_jx(language)
            && self
                .config
                .server(language)
                .is_some_and(|server| crate::install::on_path(server.command[0].as_ref()).is_none())
    }

    /// Every server the manager knows, sorted by language and root.
    pub fn status(&self) -> Vec<ServerStatus> {
        let mut list: Vec<ServerStatus> = self
            .servers
            .iter()
            .map(|(key, server)| ServerStatus {
                language: key.0.clone(),
                root: key.1.clone(),
                state: server.state.clone(),
                last_error: server.last_error.clone(),
            })
            .collect();
        list.sort_by(|a, b| (a.language.as_str(), &a.root).cmp(&(b.language.as_str(), &b.root)));
        list
    }

    /// Stops the server for `(language, root)` and starts it again. Documents are re-sent when it
    /// is ready. Clears the "not installed" mark for the language.
    pub fn restart(&mut self, language: &str, root: &Path) {
        let key = (language.to_string(), root.to_path_buf());
        let remote = self.is_remote_key(&key);
        if let Some(server) = self.servers.remove(&key) {
            self.client_keys.retain(|_, known| *known != key);
            if let Some(client) = server.client {
                stop_client(client, remote);
            }
        }
        self.unavailable.remove(&key);
        self.deferred.remove(&key);
        self.start(&key);
    }

    /// Files under `cache_root` are a remote workspace's: they form one project with that root,
    /// and its servers start with `spawner` (on the host). Replaces an earlier remote workspace.
    pub fn set_remote(&mut self, cache_root: PathBuf, spawner: Spawner) {
        self.set_remote_with_installer(cache_root, spawner, None);
    }

    /// As [`Self::set_remote`], with installation support on the host.
    pub fn set_remote_with_installer(
        &mut self,
        cache_root: PathBuf,
        spawner: Spawner,
        installer: Option<RemoteInstaller>,
    ) {
        if self.remote.is_some() {
            self.clear_remote();
        } else {
            self.reset_install_target();
        }
        self.remote = Some((cache_root, Arc::new(Mutex::new(spawner)), installer));
    }

    fn reset_install_target(&mut self) {
        self.install_epoch = self.install_epoch.wrapping_add(1);
        // Drop the receivers too. A late success must not start clients on the next host.
        for (_, install) in self.installing.drain() {
            install.cancel.store(true, Ordering::Relaxed);
        }
        self.removing.clear();
        self.lookup = None;
        self.install_asked.clear();
        self.automatic_installs.clear();
        self.remote_states.clear();
        self.out
            .retain(|reply| !matches!(reply, LspReply::InstallQuestion { .. }));
    }

    /// Stops the remote workspace's servers and forgets its documents.
    pub fn clear_remote(&mut self) {
        let Some((root, _, _)) = self.remote.take() else {
            return;
        };
        self.reset_install_target();
        let keys: Vec<Key> = self
            .servers
            .keys()
            .filter(|key| key.1 == root)
            .cloned()
            .collect();
        for key in keys {
            if let Some(server) = self.servers.remove(&key) {
                self.client_keys.retain(|_, known| *known != key);
                if let Some(client) = server.client {
                    stop_client(client, true);
                }
            }
        }
        self.deferred.retain(|key| key.1 != root);
        self.docs.retain(|path, _| !path.starts_with(&root));
        self.unavailable.retain(|key| key.1 != root);
    }

    /// Starts all of the remote workspace's known servers again, sending their open documents
    /// anew (an explicit restart).
    pub fn restart_remote(&mut self) {
        let Some(root) = self.remote.as_ref().map(|(root, _, _)| root.clone()) else {
            return;
        };
        let languages: Vec<String> = self
            .servers
            .keys()
            .filter(|key| key.1 == root)
            .map(|key| key.0.clone())
            .collect();
        for language in languages {
            self.restart(&language, &root);
        }
    }

    /// Recovers the remote workspace's ended or deferred servers after its connection came back.
    /// Servers whose streams are still healthy stay alone.
    pub fn recover_remote(&mut self) {
        let Some(root) = self.remote.as_ref().map(|(root, _, _)| root.clone()) else {
            return;
        };
        self.remote_recovery = self.remote_recovery.wrapping_add(1);
        let mut languages: Vec<String> = self
            .servers
            .iter_mut()
            .filter_map(|(key, server)| {
                (key.1 == root
                    && (matches!(server.state, ServerState::Failed(_))
                        || server.client.as_mut().is_some_and(Client::ended)))
                .then(|| key.0.clone())
            })
            .collect();
        languages.extend(
            self.deferred
                .iter()
                .filter(|key| key.1 == root)
                .map(|key| key.0.clone()),
        );
        for language in languages {
            self.restart(&language, &root);
        }
    }

    /// The project root of `path`: the remote workspace's root for its files, else found from
    /// the root markers.
    fn root_of(&self, path: &Path, language: &str) -> PathBuf {
        match &self.remote {
            Some((root, _, _)) if path.starts_with(root) => root.clone(),
            _ => find_root(path, language, &self.workspace),
        }
    }

    /// Shuts every server down: `shutdown` and `exit`, then kill after [`STOP_GRACE`].
    pub fn shutdown_all(&mut self) {
        self.client_keys.clear();
        let remote_root = self.remote.as_ref().map(|(root, _, _)| root.clone());
        for (key, server) in self.servers.drain() {
            if let Some(client) = server.client {
                stop_client(
                    client,
                    remote_root.as_ref().is_some_and(|root| *root == key.1),
                );
            }
        }
    }

    fn absolute(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workspace.join(path)
        }
    }

    fn open(&mut self, path: PathBuf, version: u64, text: String) {
        let path = self.absolute(&path);
        let Some(language) = language_for_document(&path, &text) else {
            return;
        };
        let language_id = language_id(language, &path);
        let root = self.root_of(&path, language);
        let key = (language.to_string(), root);
        let reopened = self.docs.insert(
            path.clone(),
            Doc {
                key: key.clone(),
                language_id,
                text,
                version,
                diagnostics: Vec::new(),
            },
        );
        if !self.servers.contains_key(&key) && !self.start(&key) {
            return;
        }
        if self.is_running(&key) {
            if reopened.is_some() {
                self.notify_path(&path, "textDocument/didClose");
            }
            self.send_did_open(&path);
        }
    }

    fn change(&mut self, path: PathBuf, version: u64, changes: Vec<(Option<LspRange>, String)>) {
        let path = self.absolute(&path);
        let Some(key) = self.docs.get(&path).map(|doc| doc.key.clone()) else {
            return;
        };
        let running = self
            .servers
            .get(&key)
            .filter(|server| server.state == ServerState::Running)
            .map(|server| (server.encoding, server.incremental));
        let Some(doc) = self.docs.get_mut(&path) else {
            return;
        };
        let mut wire_changes = Vec::new();
        for (range, new_text) in changes {
            if let (Some((enc, true)), Some(range)) = (running, range) {
                let (sl, sc) = char_pos_to_wire(&doc.text, range.start, enc);
                let (el, ec) = char_pos_to_wire(&doc.text, range.end, enc);
                wire_changes.push(json!({
                    "range": {
                        "start": {"line": sl, "character": sc},
                        "end": {"line": el, "character": ec},
                    },
                    "text": new_text,
                }));
            } else if running.is_some_and(|(_, incremental)| incremental) {
                wire_changes.push(json!({"text": new_text}));
            }
            apply_change(&mut doc.text, range, &new_text);
        }
        doc.version = version;
        let full_text = doc.text.clone();
        let Some((_, incremental)) = running else {
            return;
        };
        let content_changes = if incremental {
            if wire_changes.is_empty() {
                return;
            }
            Value::Array(wire_changes)
        } else {
            json!([{"text": full_text}])
        };
        let Some(uri) = path_to_uri(&path) else {
            return;
        };
        self.notify_key(
            &key,
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": content_changes,
            }),
        );
    }

    fn save(&mut self, path: PathBuf) {
        let path = self.absolute(&path);
        if self.docs.contains_key(&path) {
            self.notify_path(&path, "textDocument/didSave");
        }
    }

    fn close(&mut self, path: PathBuf) {
        let path = self.absolute(&path);
        if self.docs.contains_key(&path) {
            self.notify_path(&path, "textDocument/didClose");
        }
        self.docs.remove(&path);
    }

    fn is_running(&self, key: &Key) -> bool {
        self.servers
            .get(key)
            .is_some_and(|server| server.state == ServerState::Running)
    }

    /// Starts the server for a key. Remote process creation finishes through [`Self::poll`].
    fn start(&mut self, key: &Key) -> bool {
        let language = key.0.clone();
        if self.unavailable.contains(key) || self.deferred.contains(key) {
            return false;
        }
        let server = match self.config.server(&language) {
            Some(server) => server,
            None => return false,
        };
        let powershell = language == "powershell" && !server.command_overridden;
        let mut argv = server.command.clone();
        let id = self.next_client;
        self.next_client += 1;
        let remote = self.remote.as_ref().and_then(|(root, spawner, installer)| {
            (*root == key.1).then(|| (Arc::clone(spawner), installer.clone()))
        });
        if remote.is_none()
            && (self.config.built_in(&language) || self.missing_legacy_jx(&language))
        {
            // Never search a workspace or PATH for our own executable.
            match builtin_program() {
                Ok(program) => argv = vec![program, "jx-lsp".into(), "--stdio".into()],
                Err(error) => {
                    self.spawn_failed(key, &argv[0], error, false);
                    return false;
                }
            }
        } else if !server.command_overridden && remote.is_none() {
            if let Some(spec) = crate::install::spec(&language) {
                let name = std::ffi::OsStr::new(&argv[0]);
                let resolved = match crate::install::host_root() {
                    Ok(data) => crate::install::resolve_executable(name, &data, spec),
                    Err(_) => crate::install::on_path(name),
                };
                if let Some(program) = resolved {
                    argv[0] = program.to_string_lossy().into_owned();
                }
            }
        }
        if let Some((spawner, installer)) = remote {
            self.client_keys.insert(id, key.clone());
            self.servers.insert(
                key.clone(),
                Server {
                    id,
                    client: None,
                    state: ServerState::Starting,
                    encoding: Encoding::Utf16,
                    incremental: false,
                    queued: Vec::new(),
                    last_error: None,
                },
            );
            let result = self.spawns_tx.clone();
            let events = self.events_tx.clone();
            let key = key.clone();
            let cwd = key.1.clone();
            let name = argv[0].clone();
            let recovery = self.remote_recovery;
            let builtin = self.config.built_in(&language);
            let private = !server.command_overridden || builtin;
            let fallback =
                (builtin || self.config.legacy_jx(&language)).then(|| Arc::clone(&self.spawner));
            std::thread::spawn(move || {
                let windows = installer
                    .as_ref()
                    .is_some_and(|host| host.platform.windows());
                let resolved = match installer {
                    Some(installer) => (installer.resolve)(&language, &argv[0], private),
                    None if fallback.is_some() => Ok(None),
                    None => Ok(Some(argv[0].clone())),
                };
                let local_buffer = fallback.is_some() && matches!(resolved, Ok(None));
                let spawned = match resolved {
                    Ok(Some(program)) => {
                        argv[0] = program;
                        launch_server(
                            &mut spawner.lock().unwrap_or_else(PoisonError::into_inner),
                            powershell,
                            windows,
                            id,
                            &argv,
                            &cwd,
                            events,
                        )
                    }
                    Ok(None) => fallback.map_or_else(
                        || Err(io::ErrorKind::NotFound.into()),
                        |local| {
                            let argv = [
                                builtin_program()?,
                                "jx-lsp".into(),
                                "--stdio".into(),
                                "--buffer-only".into(),
                            ];
                            let mut spawn = local.lock().unwrap_or_else(PoisonError::into_inner);
                            spawn(id, &argv, &cwd, events)
                        },
                    ),
                    Err(error) => Err(error),
                }
                .map(|client| SpawnedClient(Some(client)));
                let _ = result.send(SpawnResult {
                    id,
                    local_buffer,
                    key,
                    name,
                    recovery,
                    result: spawned,
                });
            });
            return true;
        }
        let result = launch_server(
            &mut self.spawner.lock().unwrap_or_else(PoisonError::into_inner),
            powershell,
            cfg!(windows),
            id,
            &argv,
            &key.1,
            self.events_tx.clone(),
        );
        match result {
            Ok(client) => {
                self.install_client(key, id, client);
                true
            }
            Err(err) => {
                self.spawn_failed(key, &argv[0], err, false);
                false
            }
        }
    }

    fn install_client(&mut self, key: &Key, id: ClientId, mut client: Client) {
        let state = if client
            .request(
                "initialize",
                translate::initialize_params(&key.1, Some(std::process::id())),
                PendingKind::Initialize,
            )
            .is_some()
        {
            ServerState::Starting
        } else {
            ServerState::Failed(t!("could not send initialize"))
        };
        self.client_keys.insert(id, key.clone());
        self.servers.insert(
            key.clone(),
            Server {
                id,
                client: Some(client),
                state,
                encoding: Encoding::Utf16,
                incremental: false,
                queued: Vec::new(),
                last_error: None,
            },
        );
    }

    fn finish_remote_spawn(&mut self, spawned: SpawnResult) {
        let current = self.servers.get(&spawned.key).is_some_and(|server| {
            server.id == spawned.id
                && server.client.is_none()
                && server.state == ServerState::Starting
        });
        if !current {
            return;
        }
        match spawned.result {
            Ok(client) => {
                if spawned.local_buffer {
                    self.remote_states
                        .insert(spawned.key.0.clone(), CatalogState::LocalBuffer);
                    self.out.push(LspReply::Status {
                        message: t!("JX completion is local. Update Robotou on the SSH host for cross-module support."),
                    });
                }
                let mut client = client.take();
                let state = if client
                    .request(
                        "initialize",
                        translate::initialize_params(&spawned.key.1, None),
                        PendingKind::Initialize,
                    )
                    .is_some()
                {
                    ServerState::Starting
                } else {
                    ServerState::Failed(t!("could not send initialize"))
                };
                if let Some(server) = self.servers.get_mut(&spawned.key) {
                    server.client = Some(client);
                    server.state = state;
                }
            }
            Err(err) => {
                self.servers.remove(&spawned.key);
                self.client_keys.remove(&spawned.id);
                if waits_for_connection(&err) && spawned.recovery != self.remote_recovery {
                    self.start(&spawned.key);
                } else {
                    self.spawn_failed(&spawned.key, &spawned.name, err, true);
                }
            }
        }
    }

    fn spawn_failed(&mut self, key: &Key, name: &str, err: io::Error, remote: bool) {
        if remote && waits_for_connection(&err) {
            self.deferred.insert(key.clone());
        } else {
            self.unavailable.insert(key.clone());
        }
        let missing = err.kind() == io::ErrorKind::NotFound;
        let message = if missing {
            t!("{name} not found", name)
        } else {
            t!("{name} failed to start: {err}", name, err)
        };
        self.out.push(LspReply::Status { message });
        if missing && remote == self.remote.is_some() {
            let language = &key.0;
            if remote {
                self.remote_states
                    .insert(language.clone(), CatalogState::Missing);
                if matches!(self.remote, Some((_, _, None))) {
                    return;
                }
            }
            let may_install = self
                .config
                .server(language)
                .is_some_and(|server| server.install && !server.command_overridden);
            if may_install && crate::install::spec(language).is_some() {
                match self.config.install_policy() {
                    crate::config::InstallPolicy::Always => {
                        self.automatic_installs.insert(key.clone());
                    }
                    crate::config::InstallPolicy::Ask
                        if self.install_asked.insert(language.clone()) =>
                    {
                        self.out.push(LspReply::InstallQuestion {
                            language: language.clone(),
                            server: name.to_string(),
                        });
                    }
                    crate::config::InstallPolicy::Ask | crate::config::InstallPolicy::Never => {}
                }
            }
        }
    }

    fn is_remote_key(&self, key: &Key) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|(root, _, _)| *root == key.1)
    }

    fn handle(&mut self, client_id: ClientId, incoming: Incoming) {
        let Some(key) = self.client_keys.get(&client_id).cloned() else {
            return;
        };
        let current = self
            .servers
            .get(&key)
            .is_some_and(|server| server.id == client_id);
        if !current {
            // A server that was restarted or stopped: its late messages are ignored.
            if matches!(incoming, Incoming::Closed { .. }) {
                self.client_keys.remove(&client_id);
            }
            return;
        }
        match incoming {
            Incoming::Response { id, result } => {
                let pending = self
                    .servers
                    .get_mut(&key)
                    .and_then(|server| server.client.as_mut())
                    .and_then(|client| client.take_pending(id));
                match pending {
                    Some(PendingKind::Initialize) => self.on_initialized(&key, result),
                    Some(PendingKind::Call(call)) => self.on_call_result(call, result),
                    Some(PendingKind::Shutdown) | None => {}
                }
            }
            Incoming::Notification { method, params } => match method.as_str() {
                "textDocument/publishDiagnostics" => self.on_diagnostics(params),
                "window/showMessage" | "window/logMessage" => {
                    tracing::info!(
                        server = key.0.as_str(),
                        "{}",
                        params["message"].as_str().unwrap_or("")
                    );
                }
                _ => {}
            },
            Incoming::Request { method, params, .. } => {
                if method == "workspace/applyEdit" {
                    self.on_apply_edit(&key, params);
                }
            }
            Incoming::Closed { reason } => self.on_closed(&key, reason),
        }
    }

    fn on_initialized(&mut self, key: &Key, result: Result<Value, RpcError>) {
        let remote = self.is_remote_key(key);
        let Some(server) = self.servers.get_mut(key) else {
            return;
        };
        let value = match result {
            Ok(value) => value,
            Err(err) => {
                let message = t!("initialize failed: {message}", message = err.message);
                server.state = ServerState::Failed(message.clone());
                server.last_error = Some(message.clone());
                let client = server.client.take();
                server.queued.clear();
                if let Some(client) = client {
                    stop_client(client, remote);
                }
                self.out.push(LspReply::Status {
                    message: format!("{}: {message}", key.0),
                });
                return;
            }
        };
        let (encoding, incremental) = translate::negotiated(&value);
        let (completion, signature, signature_retrigger) = translate::triggers(&value);
        self.out.push(LspReply::Triggers {
            language: key.0.clone(),
            completion,
            signature,
            signature_retrigger,
        });
        server.encoding = encoding;
        server.incremental = incremental;
        server.state = ServerState::Running;
        let queued = std::mem::take(&mut server.queued);
        if let Some(client) = server.client.as_ref() {
            client.notify("initialized", json!({}));
            // Some servers load their settings only on this notification: pyright, given the
            // workspaceFolders capability, analyses nothing until it arrives. `null` tells them to
            // pull settings through `workspace/configuration`, which gets defaults.
            client.notify(
                "workspace/didChangeConfiguration",
                json!({ "settings": null }),
            );
        }
        let mut paths: Vec<PathBuf> = self
            .docs
            .iter()
            .filter(|(_, doc)| doc.key == *key)
            .map(|(path, _)| path.clone())
            .collect();
        paths.sort();
        for path in &paths {
            self.send_did_open(path);
        }
        for call in queued {
            self.send_call(call);
        }
    }

    fn on_call_result(&mut self, call: LspCall, result: Result<Value, RpcError>) {
        let Some(doc) = self.docs.get(&call.path) else {
            return;
        };
        let value = match result {
            Ok(value) => value,
            Err(err) => {
                // Content modified: the server is busy with a newer version; nothing to show.
                if err.code == -32801 {
                    return;
                }
                if err.code == -32601 {
                    self.out.push(LspReply::Status {
                        message: unsupported_message(&call.kind),
                    });
                } else {
                    self.out.push(LspReply::Error {
                        message: err.message,
                    });
                }
                return;
            }
        };
        // Answers about positions in an older text would land in the wrong place.
        let stale_for_text = matches!(
            call.kind,
            LspCallKind::Hover { .. }
                | LspCallKind::Completion { .. }
                | LspCallKind::SignatureHelp { .. }
                | LspCallKind::Rename { .. }
                | LspCallKind::Format { .. }
                | LspCallKind::CodeActions { .. }
        );
        if stale_for_text && call.version < doc.version {
            return;
        }
        let Some(server) = self.servers.get(&doc.key) else {
            return;
        };
        let encoding = server.encoding;
        let key = doc.key.clone();
        let docs = &self.docs;
        let text_of = |path: &Path| read_text(docs, path);
        let reply = translate::reply_for(&call, value, encoding, &text_of as &TextOf<'_>);
        match reply {
            Ok(Some(reply)) => self.push_reply(&key, reply),
            Ok(None) => {}
            Err(message) => self.out.push(LspReply::Error { message }),
        }
    }

    fn on_diagnostics(&mut self, params: Value) {
        let Some(path) = params
            .get("uri")
            .and_then(Value::as_str)
            .and_then(uri_to_path)
        else {
            return;
        };
        let key = self.docs.get(&path).map(|doc| doc.key.clone());
        let encoding = key
            .and_then(|key| self.servers.get(&key))
            .map_or(Encoding::Utf16, |server| server.encoding);
        let raw = params
            .get("diagnostics")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let reply = {
            let docs = &self.docs;
            let text_of = |p: &Path| read_text(docs, p);
            translate::diagnostics(params, encoding, &text_of as &TextOf<'_>)
        };
        match reply {
            Ok(Some(reply)) => {
                if let Some(doc) = self.docs.get_mut(&path) {
                    doc.diagnostics = raw;
                }
                self.out.push(reply);
            }
            Ok(None) => {}
            Err(message) => tracing::warn!("{message}"),
        }
    }

    fn on_apply_edit(&mut self, key: &Key, params: Value) {
        let encoding = self
            .servers
            .get(key)
            .map_or(Encoding::Utf16, |server| server.encoding);
        let Some(edit) = params.get("edit").cloned() else {
            return;
        };
        let Ok(edit) = serde_json::from_value::<lsp_types::WorkspaceEdit>(edit) else {
            tracing::warn!("workspace/applyEdit with an unreadable edit");
            return;
        };
        let edits = {
            let docs = &self.docs;
            let text_of = |p: &Path| read_text(docs, p);
            translate::workspace_edit(&edit, encoding, &text_of as &TextOf<'_>)
        };
        if !edits.is_empty() {
            self.push_reply(key, LspReply::WorkspaceEdit { edits });
        }
    }

    /// Hands on an answer of the server `key`. A server here knew a remote workspace's copies only
    /// before that workspace was opened: its edits to them are for an older text.
    fn push_reply(&mut self, key: &Key, reply: LspReply) {
        let remote = self.remote.as_ref().map(|(root, _, _)| root);
        let outdated = remote.filter(|root| **root != key.1).is_some_and(|root| {
            let in_copies =
                |edits: &FileEdits| edits.iter().any(|(path, _)| path.starts_with(root));
            match &reply {
                LspReply::WorkspaceEdit { edits } => in_copies(edits),
                LspReply::CodeActions { items } => items
                    .iter()
                    .filter_map(|item| item.edit.as_ref())
                    .any(in_copies),
                _ => false,
            }
        });
        self.out.push(if outdated {
            LspReply::Status {
                message: t!("not applied: it was made for files open before the remote workspace"),
            }
        } else {
            reply
        });
    }

    fn on_closed(&mut self, key: &Key, reason: String) {
        let Some(server) = self.servers.get_mut(key) else {
            return;
        };
        if server.state == ServerState::Stopped {
            return;
        }
        server.state = ServerState::Failed(reason.clone());
        server.last_error = Some(reason.clone());
        server.client = None;
        server.queued.clear();
        self.out.push(LspReply::Status {
            message: t!(
                "{language} server stopped: {reason}",
                language = key.0,
                reason
            ),
        });
    }

    fn send_did_open(&mut self, path: &Path) {
        let Some(doc) = self.docs.get(path) else {
            return;
        };
        let Some(uri) = path_to_uri(path) else {
            return;
        };
        let params = json!({"textDocument": {
            "uri": uri,
            "languageId": doc.language_id,
            "version": doc.version,
            "text": doc.text,
        }});
        let key = doc.key.clone();
        self.notify_key(&key, "textDocument/didOpen", params);
    }

    fn notify_path(&self, path: &Path, method: &str) {
        let Some(doc) = self.docs.get(path) else {
            return;
        };
        let Some(uri) = path_to_uri(path) else {
            return;
        };
        self.notify_key(&doc.key, method, json!({"textDocument": {"uri": uri}}));
    }

    fn notify_key(&self, key: &Key, method: &str, params: Value) {
        if let Some(client) = self
            .servers
            .get(key)
            .and_then(|server| server.client.as_ref())
        {
            client.notify(method, params);
        }
    }

    /// Builds and sends the request for a call to a running server. Calls for documents that are
    /// no longer open are dropped.
    fn send_call(&mut self, call: LspCall) {
        let Some(uri) = path_to_uri(&call.path) else {
            return;
        };
        let Some(doc) = self.docs.get(&call.path) else {
            return;
        };
        let Some(server) = self.servers.get_mut(&doc.key) else {
            return;
        };
        let encoding = server.encoding;
        let (method, params) =
            translate::request_for(&call, &uri, &doc.text, encoding, &doc.diagnostics);
        if let Some(client) = server.client.as_mut() {
            client.request(method, params, PendingKind::Call(call));
        }
    }
}

impl Drop for LspManager {
    fn drop(&mut self) {
        self.reset_install_target();
        self.shutdown_all();
    }
}

fn builtin_program() -> io::Result<String> {
    std::env::current_exe()?
        .into_os_string()
        .into_string()
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

fn stop_client(client: Client, remote: bool) {
    if remote {
        std::thread::spawn(move || client.stop(STOP_GRACE));
    } else {
        client.stop(STOP_GRACE);
    }
}

/// The text of a document: the open copy, else the file on disk.
/// What to tell the user when a server does not implement the request.
fn unsupported_message(kind: &LspCallKind) -> String {
    match kind {
        LspCallKind::Format { .. } => {
            t!("no formatter: the language server cannot format this file")
        }
        LspCallKind::Rename { .. } => t!("the language server cannot rename here"),
        LspCallKind::CodeActions { .. } => t!("the language server has no code actions here"),
        LspCallKind::SignatureHelp { .. } => {
            t!("the language server has no signature help here")
        }
        LspCallKind::Symbols => t!("the language server does not list symbols"),
        _ => t!("the language server does not support this request"),
    }
}

fn read_text<'a>(docs: &'a HashMap<PathBuf, Doc>, path: &Path) -> Option<Cow<'a, str>> {
    match docs.get(path) {
        Some(doc) => Some(Cow::Borrowed(doc.text.as_str())),
        None => std::fs::read_to_string(path).ok().map(Cow::Owned),
    }
}

#[cfg(test)]
mod powershell_tests {
    use super::*;

    #[test]
    fn only_wrap_resolved_default_scripts_for_the_target_platform() {
        let (tx, rx) = channel();
        let mut spawn: Spawner = Box::new(move |_, argv, _, _| {
            tx.send(argv.to_vec()).unwrap();
            Err(io::ErrorKind::NotFound.into())
        });
        let mut run = |name: &str, windows, default| {
            launch_server(
                &mut spawn,
                default,
                windows,
                1,
                &[name.into(), "-Stdio".into()],
                Path::new("."),
                channel().0,
            )
            .err()
            .unwrap()
            .kind()
        };
        let unix = "/host path/Start-EditorServices.ps1";
        let win = r"C:\Host Path\Start-EditorServices.ps1";
        for (path, windows) in [
            ("Start-EditorServices.ps1", false),
            ("./script.ps1", false),
            (win, false),
            (unix, true),
        ] {
            assert_eq!(run(path, windows, true), io::ErrorKind::NotFound);
        }
        assert!(rx.try_recv().is_err());
        for (path, windows) in [(unix, false), (win, true)] {
            assert_eq!(run(path, windows, true), io::ErrorKind::Other);
            assert_eq!(
                rx.try_recv().unwrap(),
                [
                    "pwsh",
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-File",
                    path,
                    "-Stdio"
                ]
            );
        }
        assert_eq!(run("custom", false, false), io::ErrorKind::NotFound);
        assert_eq!(rx.try_recv().unwrap(), ["custom", "-Stdio"]);
    }
}

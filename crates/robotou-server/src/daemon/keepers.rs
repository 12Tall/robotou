//! One private, detached terminal host per manager directory. The host owns
//! the PTYs, screen buffers and instance ids. The manager owns none of them.
//! Reuse the same authenticated v2 endpoint across compatible upgrades.
use super::*;
use crate::client::{self, Client};
use crate::proto::{WorkspaceList, CAN_TERMINAL_KEEPER, CAN_TERMINAL_MANAGER};

const HOST: &str = "pty-v1";
/// How long a stop waits for the host to let go of its place: more than the two seconds the host
/// gives its own clients.
const STOP_WAIT: Duration = Duration::from_secs(5);

pub(crate) fn endpoint(owner: &Place) -> Place {
    Place::at(owner.dir().join(HOST))
}

pub(crate) fn has_live(owner: &Place) -> bool {
    let place = endpoint(owner);
    !place.dir().is_symlink() && holds(&place)
}

pub(crate) fn ensure_stopped(owner: &Place) -> io::Result<()> {
    let place = endpoint(owner);
    if directory(place.dir())? && holds(&place) {
        return Err(io::Error::other("terminal host is still running"));
    }
    Ok(())
}

fn directory(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(m) if m.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::other("invalid terminal keeper directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) enum Role {
    Embedded,
    Manager(Host),
    Keeper(Place),
}

impl Role {
    pub(super) fn manager(&self) -> Option<&Host> {
        match self {
            Self::Manager(pool) => Some(pool),
            _ => None,
        }
    }
    pub(super) fn capability(&self) -> Option<&'static str> {
        match self {
            Self::Keeper(_) => Some(CAN_TERMINAL_KEEPER),
            Self::Manager(_) => Some(CAN_TERMINAL_MANAGER),
            Self::Embedded => None,
        }
    }
}

/// Only real executables can start an independent keeper. Embedded servers
/// (including the unwritable-home fallback) retain their in-process semantics.
pub(crate) fn serve_manager(place: &Place, exe: &Path) -> Result<(), ServeError> {
    let host = Host::new(place, exe)?;
    serve_role(
        place,
        crate::cli::IDLE,
        KEPT_PROCESS_IDLE,
        Role::Manager(host),
        || {},
    )
}

pub(crate) fn serve_keeper(place: &Place) -> Result<(), ServeError> {
    let dir = place.dir();
    let owner = dir
        .parent()
        .map(Place::at)
        .filter(|p| endpoint(p) == *place)
        .ok_or_else(|| io::Error::other("invalid terminal host address"))?;
    if !directory(dir)? {
        return Err(io::Error::other("missing terminal host directory").into());
    }
    serve_role(
        place,
        Duration::from_secs(2),
        KEPT_PROCESS_IDLE,
        Role::Keeper(owner),
        || {},
    )
}

pub(super) struct Host {
    place: Place,
    exe: PathBuf,
    // Only a sibling started alongside a pre-keeper daemon may consult it.
    legacy: Option<Place>,
    drained: AtomicBool,
    // Serialize discovery/start with explicit shutdown, never with PTY traffic.
    stopping: Mutex<bool>,
}

impl Host {
    fn new(place: &Place, exe: &Path) -> io::Result<Self> {
        place.create_dir()?;
        let address = endpoint(place);
        directory(address.dir())?;
        let legacy = place
            .dir()
            .parent()
            .map(Place::at)
            .filter(|p| p.protocol_sibling() == *place && holds(p));
        Ok(Self {
            place: address,
            exe: exe.into(),
            legacy,
            drained: AtomicBool::new(false),
            stopping: Mutex::new(false),
        })
    }

    fn legacy(&self) -> io::Result<Option<(Place, WorkspaceList)>> {
        let Some(place) = self
            .legacy
            .as_ref()
            .filter(|_| !self.drained.load(Ordering::Relaxed))
        else {
            return Ok(None);
        };
        match Client::connect(place) {
            Ok(client) if !client.can(CAN_TERMINAL_MANAGER) && !client.can(CAN_TERMINAL_KEEPER) => {
                let list = client.workspaces()?;
                if !list.workspaces.is_empty() || !list.unassigned.is_empty() {
                    return Ok(Some((place.clone(), list)));
                }
            }
            Ok(_) => {}
            Err(e)
                if client::other_version(&e).is_some()
                    || (client::no_server(&e) && !holds(place)) => {}
            Err(e) => return Err(e),
        }
        // Do not keep the old daemon alive by polling it after it drains.
        self.drained.store(true, Ordering::Relaxed);
        Ok(None)
    }

    pub(super) fn occupied(&self) -> bool {
        holds(&self.place)
    }

    /// Never infer ownership from a process id or an unverified socket.
    fn connect(place: &Place) -> io::Result<Option<Client>> {
        if !directory(place.dir())? || !holds(place) {
            return Ok(None);
        }
        match Client::connect(place) {
            Ok(c) if c.can(CAN_TERMINAL_KEEPER) => Ok(Some(c)),
            Ok(_) => Err(io::Error::other("unexpected terminal endpoint")),
            Err(e) if client::no_server(&e) && !holds(place) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(super) fn inventory(&self) -> io::Result<WorkspaceList> {
        let mut list = self.legacy()?.map(|(_, list)| list).unwrap_or_default();
        if let Some(c) = Self::connect(&self.place)? {
            let mut extra = c.workspaces()?;
            list.unassigned.append(&mut extra.unassigned);
            for mut group in extra.workspaces {
                if let Some(existing) = list.workspaces.iter_mut().find(|w| w.root == group.root) {
                    existing.sessions.append(&mut group.sessions);
                } else {
                    list.workspaces.push(group);
                }
            }
        }
        list.workspaces.sort_by(|a, b| a.root.cmp(&b.root));
        for ws in &mut list.workspaces {
            ws.sessions
                .sort_by(|a, b| a.session.name.cmp(&b.session.name));
        }
        list.unassigned
            .sort_by(|a, b| a.session.name.cmp(&b.session.name));
        Ok(list)
    }

    pub(super) fn endpoint(&self, name: &str, create: bool) -> io::Result<(Place, bool)> {
        let stopping = lock(&self.stopping);
        if *stopping {
            return Err(io::Error::other("server stopping"));
        }
        if let Some((old, list)) = self.legacy()? {
            if list
                .workspaces
                .iter()
                .flat_map(|w| &w.sessions)
                .chain(&list.unassigned)
                .any(|s| s.session.name == name)
            {
                return Ok((old, true));
            }
        }
        let place = self.place.clone();
        if directory(place.dir())? && holds(&place) {
            return Ok((place, false));
        }
        if !create {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such terminal"));
        }
        place.create_dir()?;
        let c = client::start_and_connect(&place, || {
            let args = [
                "server".into(),
                "terminal-keeper".into(),
                "--dir".into(),
                place.dir().to_string_lossy().into_owned(),
            ];
            client::start_apart(&self.exe, &args, None)
        })?;
        if !c.can(CAN_TERMINAL_KEEPER) {
            return Err(io::Error::other("unexpected terminal endpoint"));
        }
        Ok((place, false))
    }

    /// Only explicit server stop/uninstall may terminate shells. A lost
    /// manager or a scheduled restart must never reach this path.
    pub(super) fn stop_all(&self) -> io::Result<()> {
        let mut stopping = lock(&self.stopping);
        if let Some(c) = Self::connect(&self.place)? {
            c.stop()?;
            drop(c);
            // It answers before it winds down. Left alone, it would look like a host whose manager
            // was lost, and the next command would start a manager for it again.
            let since = Instant::now();
            while holds(&self.place) && since.elapsed() < STOP_WAIT {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        *stopping = true;
        Ok(())
    }
}

//! The server a local workspace uses (M10): the user's when it can do what this robotou needs,
//! started when none runs. An older one is left alone, as it may keep terminals: another is started
//! beside it, and the older goes by itself once it has nothing to do. Where none can run apart from
//! robotou, the same server runs on a thread of it.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use crate::client::{no_server, start_and_connect, Client, START_TIMEOUT};
use crate::place::Place;
use crate::proto::{Environment, CAN};

/// A connection to the local server.
pub struct Local {
    pub client: Client,
    /// Why the server runs on a thread of robotou, when it does: its jobs end with robotou then.
    pub on_a_thread: Option<String>,
}

/// Connects to the user's server, or one beside it, starting it from `exe` (robotou) when needed.
/// Programs and jobs of the client run in `environment`.
pub fn connect(exe: &Path, environment: Environment) -> io::Result<Local> {
    match Place::user() {
        Ok(place) => connect_at(&place, exe, environment),
        Err(e) => finish(Err(e), environment),
    }
}

/// [`connect`] for the server at `place`.
pub fn connect_at(place: &Place, exe: &Path, environment: Environment) -> io::Result<Local> {
    connect_with(place, environment, |place| crate::client::start(place, exe))
}

pub(crate) fn connect_with(
    place: &Place,
    environment: Environment,
    start: impl Fn(&Place) -> io::Result<()>,
) -> io::Result<Local> {
    let start_at = |place: &Place| {
        // Known at once where nothing can be written, not after waiting for a server that
        // could not start.
        place.create_dir()?;
        start_and_connect(place, || start(place))
    };
    let apart = match at(place) {
        Found::Good(client) => Ok(client),
        Found::Nothing => start_at(place),
        Found::Other(_) => match at(&place.beside()) {
            Found::Good(client) => Ok(client),
            Found::Nothing => start_at(&place.beside()),
            Found::Other(why) => Err(why),
        },
    };
    finish(apart, environment)
}

/// The connection made, or one to a server on a thread when there is none.
fn finish(apart: io::Result<Client>, environment: Environment) -> io::Result<Local> {
    let (client, on_a_thread) = match apart {
        Ok(client) => (client, None),
        Err(why) => {
            let client = on_a_thread()?;
            (client, Some(WHY.get_or_init(|| why.to_string()).clone()))
        }
    };
    Ok(Local {
        client: client.with_environment(environment)?,
        on_a_thread,
    })
}

/// What runs at a place.
enum Found {
    /// A server that can do all this robotou's can.
    Good(Client),
    /// One that cannot, or does not answer as it should: why not.
    Other(io::Error),
    Nothing,
}

fn at(place: &Place) -> Found {
    match Client::connect(place) {
        Ok(client) if CAN.iter().all(|what| client.can(what)) => Found::Good(client),
        Err(e) if no_server(&e) => Found::Nothing,
        Ok(_) => Found::Other(io::Error::other("the robotou server here is an older one")),
        Err(e) => Found::Other(e),
    }
}

/// Why this process first had to run the server on a thread.
static WHY: OnceLock<String> = OnceLock::new();

/// Why the server runs on a thread of this process, once it had to; never waits.
pub fn why_on_a_thread() -> Option<&'static str> {
    WHY.get().map(String::as_str)
}

/// Where the server on a thread of this process is.
static RUNNING: Mutex<Option<Place>> = Mutex::new(None);

#[cfg(test)]
pub(crate) fn thread_dir() -> Option<PathBuf> {
    let running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
    running.as_ref().map(|place| place.dir().to_path_buf())
}

/// The server on a thread of this process, started when it does not run.
fn on_a_thread() -> io::Result<Client> {
    let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(client) = running.as_ref().and_then(|p| Client::connect(p).ok()) {
        return Ok(client);
    }
    let place = Place::at(private_dir()?);
    let (ready, started) = std::sync::mpsc::channel();
    {
        let place = place.clone();
        std::thread::spawn(move || {
            let served = crate::daemon::serve(&place, crate::cli::IDLE, || {
                let _ = ready.send(());
            });
            let _ = std::fs::remove_dir_all(place.dir());
            served
        });
    }
    started
        .recv_timeout(START_TIMEOUT)
        .map_err(|_| io::Error::other("the server did not start on a thread"))?;
    let client = Client::connect(&place)?;
    *running = Some(place);
    Ok(client)
}

/// Stops the server on a thread of this process, if one runs, and waits for its folder to go: for
/// when robotou quits.
pub fn end() {
    let running = RUNNING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(place) = running else { return };
    if let Ok(client) = Client::connect(&place) {
        let _ = client.stop();
    }
    let since = std::time::Instant::now();
    while place.dir().exists() && since.elapsed() < std::time::Duration::from_secs(2) {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A new folder of this process's own among the temporary files, which others cannot have made
/// before.
fn private_dir() -> io::Result<PathBuf> {
    let mut bytes = [0u8; 8];
    getrandom::getrandom(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    let name: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let dir = std::env::temp_dir().join(format!("robotou-{name}"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    }
    // On Windows the user's temporary folder is private already.
    #[cfg(not(unix))]
    std::fs::create_dir(&dir)?;
    Ok(dir)
}

//! Local terminals kept running apart from robotou, so `detach` can leave them running and the
//! next start reattaches to them; `quit` ends them. They are kept by robotou's own server
//! (`robotou server`), once the app has said where its executable is (see [`use_server`]).
//! Without it shells run directly and end with robotou. An older robotou kept them in tmux: what
//! still runs there is left alone (see [`left_in_tmux`]).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use robotou_core::sessions::KeptSession;
use robotou_server::{Client, Place};

/// robotou's server: its place and the executable that runs it.
struct Server {
    place: Place,
    exe: PathBuf,
}

static SERVER: OnceLock<Option<Server>> = OnceLock::new();

/// Keeps new terminals in the server that `exe server run` starts. The app calls this at start;
/// without it (as in tests, whose executable is no robotou) terminals are not kept.
pub fn use_server(exe: PathBuf) {
    let _ = SERVER.set(Place::user().ok().map(|place| Server { place, exe }));
}

/// As [`use_server`], with the server at `place`: for tests.
pub fn use_server_at(place: Place, exe: PathBuf) {
    let _ = SERVER.set(Some(Server { place, exe }));
}

fn server() -> Option<&'static Server> {
    SERVER.get().and_then(Option::as_ref)
}

/// The server's client, when it runs. Asking does not start it.
pub fn client() -> Option<Client> {
    robotou_server::stdio::workspace_server(&server()?.place)
        .ok()?
        .1
}

/// A separate connection used by the terminal's kept-session probe transport.
pub fn probe_client() -> Option<Client> {
    client().filter(|client| client.can(robotou_server::proto::CAN_PROBE_ADMISSION))
}

/// Whether terminals can be kept here: whether a server runs, or can, apart from this process.
pub fn available() -> bool {
    let Some(server) = server() else {
        return false;
    };
    match robotou_server::local::why_on_a_thread() {
        // One that runs already, such as an older one, still keeps them.
        Some(_) => client().is_some(),
        None => server.place.create_dir().is_ok(),
    }
}

/// Whether shells an older robotou kept in tmux (`tmux -L robotou`) still run: whether its tmux
/// server, which ends with its last session, answers.
pub fn left_in_tmux() -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let Ok(me) = std::fs::metadata("/proc/self") else {
            return false;
        };
        let folder = std::env::var_os("TMUX_TMPDIR").filter(|dir| !dir.is_empty());
        let folder = folder.map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
        answers(&folder.join(format!("tmux-{}/robotou", me.uid())))
    }
    #[cfg(not(unix))]
    false
}

#[cfg(unix)]
fn answers(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// The program and arguments that show the kept session `name` in a terminal, making it first
/// (running `shell` in `cwd`) when it is not there: `robotou server attach`. `None` when terminals
/// are not kept here.
pub fn attach_command(name: &str, cwd: &Path, shell: &str) -> Option<(String, Vec<String>)> {
    attach_command_with_history(name, cwd, shell, true)
}

pub fn attach_command_with_history(
    name: &str,
    cwd: &Path,
    shell: &str,
    integration: bool,
) -> Option<(String, Vec<String>)> {
    attach_command_with_probe(name, cwd, shell, integration, None)
}

/// Builds the relay command with a terminal-chosen attachment identity.
pub fn attach_command_with_probe(
    name: &str,
    cwd: &Path,
    shell: &str,
    integration: bool,
    attachment: Option<u64>,
) -> Option<(String, Vec<String>)> {
    let server = server()?;
    let mut args = vec![
        "server".to_string(),
        "attach".into(),
        name.into(),
        "--robotou-pane".into(),
        "--cwd".into(),
        cwd.to_string_lossy().into_owned(),
        "--shell".into(),
        shell.into(),
    ];
    if integration {
        args.push("--robotou-shell-integration".into());
    }
    if let Some(attachment) = attachment {
        args.push("--robotou-attachment".into());
        args.push(attachment.to_string());
    }
    args.push("--dir".into());
    args.push(server.place.dir().to_string_lossy().into_owned());
    Some((server.exe.to_string_lossy().into_owned(), args))
}

/// A session name for the `n`th kept shell of the workspace at `root`: workspaces get
/// names of their own, so two of them never share a shell.
pub fn session_name(root: &Path, n: usize) -> String {
    format!("{}{n}", workspace_prefix(root))
}

/// What the names of the workspace at `root`'s kept shells start with: `robotou-<hash>-`.
pub fn workspace_prefix(root: &Path) -> String {
    // FNV-1a: stable across builds, unlike the standard hasher, so names stay meaningful.
    let mut hash: u32 = 0x811c_9dc5;
    for byte in root.to_string_lossy().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("robotou-{hash:08x}-")
}

/// Whether the session `name` is shown in a terminal now: another robotou in the same folder
/// has it, so attaching to it as well would mirror one shell in both.
pub fn attached(name: &str) -> bool {
    session(name).is_some_and(|s| s.clients > 0)
}

/// Ends the session `name` (and what runs in it). Nothing when it is gone already.
pub fn end(name: &str) {
    if let Some(client) = client() {
        let _ = client.kill(name);
    }
}

/// Types Ctrl+C into the session `name`, as a key pressed in it would.
pub fn interrupt(name: &str) {
    if let Some(client) = client() {
        let _ = client.interrupt(name);
    }
}

/// Stops showing the session `name` in every terminal (it keeps running); a robotou showing it
/// is told so and does not show it again on its own. Not for a session shown here: that one
/// would go too.
pub fn detach(name: &str) {
    if let Some(client) = client() {
        let _ = client.detach_others(name);
    }
}

/// The directory the shell of session `name` is in now.
pub fn current_dir(name: &str) -> Option<String> {
    session(name).map(|s| s.dir).filter(|dir| !dir.is_empty())
}

/// The kept sessions running here (every workspace's); none when the server does not run.
pub fn list() -> Vec<KeptSession> {
    client().and_then(|c| list_on(&c).ok()).unwrap_or_default()
}

/// Keep the listing and any subsequent display-name updates on the same connection.
pub fn list_on(client: &Client) -> std::io::Result<Vec<KeptSession>> {
    Ok(client.list()?.into_iter().map(listed_session).collect())
}

pub fn listed_session(s: robotou_server::proto::SessionInfo) -> KeptSession {
    KeptSession {
        name: s.name,
        display_name: s.display_name,
        clients: s.clients,
        activity: s.activity,
        command: s.command,
        dir: s.dir,
    }
}

fn session(name: &str) -> Option<KeptSession> {
    list().into_iter().find(|s| s.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_per_workspace_and_numbered() {
        let a = session_name(Path::new("/home/me/a"), 1);
        assert!(a.starts_with("robotou-") && a.ends_with("-1"), "{a}");
        assert_eq!(a, session_name(Path::new("/home/me/a"), 1), "stable");
        assert_ne!(a, session_name(Path::new("/home/me/b"), 1));
    }

    #[cfg(unix)]
    #[test]
    fn a_tmux_server_is_noticed_only_while_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("robotou");
        assert!(!answers(&socket), "no socket");
        let running = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(answers(&socket));
        drop(running);
        assert!(!answers(&socket), "its socket is left behind");
    }

    #[test]
    fn without_the_server_nothing_is_kept() {
        // Tests never register the server: their executable is no robotou.
        assert!(!available());
        assert!(attach_command("robotou-x-1", Path::new("/p"), "/bin/sh").is_none());
        assert!(list().is_empty());
    }
}

//! Local terminals kept running apart from robotou, so `detach` can leave them running and the
//! next start reattaches to them; `quit` ends them. They are kept by robotou's own server
//! (`robotou server`, on every system) once the app has said where its executable is (see
//! [`use_server`]); else by tmux on robotou's own tmux server (`tmux -L robotou`, apart from
//! the user's). Sessions tmux keeps already stay with it. Without either, shells run directly
//! and end with robotou, as before.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use robotou_core::tmux::{parse_list, TmuxSession, LIST_FORMAT};
use robotou_server::{Client, Place};

/// The socket name of robotou's tmux server.
pub const SOCKET: &str = "robotou";

/// robotou's server: its place and the executable that runs it.
struct Server {
    place: Place,
    exe: PathBuf,
}

static SERVER: OnceLock<Option<Server>> = OnceLock::new();

/// Keeps new terminals in the server that `exe server run` starts. The app calls this at start;
/// without it (as in tests, whose executable is no robotou) only tmux keeps terminals.
pub fn use_server(exe: PathBuf) {
    let _ = SERVER.set(Place::user().ok().map(|place| Server { place, exe }));
}

fn server() -> Option<&'static Server> {
    SERVER.get().and_then(Option::as_ref)
}

/// Whether terminals can be kept here: by the server, or by tmux.
pub fn available() -> bool {
    server().is_some() || tmux_available()
}

/// Whether `tmux` runs here (checked once). Never on Windows.
pub fn tmux_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        cfg!(unix)
            && Command::new("tmux")
                .arg("-V")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
    })
}

/// The program and arguments that show the kept session `name` in a terminal, making it first
/// (running `shell` in `cwd`) when it is not there: `robotou server attach`, or `tmux` for a
/// session tmux keeps already (or when there is no server).
pub fn attach_command(name: &str, cwd: &Path, shell: &str) -> (String, Vec<String>) {
    match server() {
        Some(server) if !in_tmux(name) => {
            let args = [
                "server",
                "attach",
                name,
                "--cwd",
                &cwd.to_string_lossy(),
                "--shell",
                shell,
                "--dir",
                &server.place.dir().to_string_lossy(),
            ];
            (
                server.exe.to_string_lossy().into_owned(),
                args.iter().map(|s| s.to_string()).collect(),
            )
        }
        _ => ("tmux".to_string(), attach_args(name, cwd, shell)),
    }
}

fn in_tmux(name: &str) -> bool {
    tmux_available() && tmux_list().iter().any(|s| s.name == name)
}

/// A tmux session name for the `n`th kept shell of the workspace at `root`: workspaces get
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

/// The arguments of `tmux` that attach to the session `name`, made first (running `shell` in
/// `cwd`) when it is not there. Its status bar is off, so it looks like a plain shell, and Esc
/// reaches robotou at once.
pub fn attach_args(name: &str, cwd: &Path, shell: &str) -> Vec<String> {
    [
        "-u",
        "-L",
        SOCKET,
        "new-session",
        "-A",
        "-s",
        name,
        "-c",
        &cwd.to_string_lossy(),
        shell,
        ";",
        "set-option",
        "-q",
        "status",
        "off",
        ";",
        "set-option",
        "-s",
        "escape-time",
        "0",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Whether the session `name` is shown in a terminal now: another robotou in the same folder
/// has it, so attaching to it as well would mirror one shell in both.
pub fn attached(name: &str) -> bool {
    session(name).is_some_and(|s| s.clients > 0)
}

/// Ends the session `name` (and what runs in it). Nothing when it is gone already.
pub fn end(name: &str) {
    if let Some(client) = server().and_then(|s| Client::connect(&s.place).ok()) {
        let _ = client.kill(name);
    }
    if tmux_available() {
        let _ = tmux(&["kill-session", "-t", &format!("={name}")]);
    }
}

/// Types Ctrl+C into the session `name`, as a key pressed in it would.
pub fn interrupt(name: &str) {
    if let Some(client) = server().and_then(|s| Client::connect(&s.place).ok()) {
        let _ = client.interrupt(name);
    }
    if tmux_available() {
        let _ = tmux(&["send-keys", "-t", &format!("={name}"), "C-c"]);
    }
}

/// Stops showing the session `name` in every terminal (it keeps running); a robotou showing it
/// is told so and does not show it again on its own. Not for a session shown here: that one
/// would go too.
pub fn detach(name: &str) {
    if let Some(client) = server().and_then(|s| Client::connect(&s.place).ok()) {
        let _ = client.detach_others(name);
    }
    if tmux_available() {
        let _ = tmux(&["detach-client", "-s", &format!("={name}")]);
    }
}

/// The directory the shell of session `name` is in now.
pub fn current_dir(name: &str) -> Option<String> {
    session(name).map(|s| s.dir).filter(|dir| !dir.is_empty())
}

/// The kept sessions running here (every workspace's), the server's and tmux's; none when
/// neither runs. Asking does not start the server.
pub fn list() -> Vec<TmuxSession> {
    let mut sessions: Vec<TmuxSession> = server()
        .and_then(|s| Client::connect(&s.place).ok())
        .and_then(|client| client.list().ok())
        .unwrap_or_default()
        .into_iter()
        .map(|s| TmuxSession {
            name: s.name,
            clients: s.clients,
            activity: s.activity,
            command: s.command,
            dir: s.dir,
        })
        .collect();
    if tmux_available() {
        sessions.extend(tmux_list());
    }
    sessions
}

fn tmux_list() -> Vec<TmuxSession> {
    tmux(&["list-sessions", "-F", LIST_FORMAT])
        .map(|out| parse_list(&out))
        .unwrap_or_default()
}

/// The session called exactly `name`, from the list of them: asking tmux for a target instead
/// answers with another session on some versions when `name` is not there (yet).
fn session(name: &str) -> Option<TmuxSession> {
    list().into_iter().find(|s| s.name == name)
}

/// Runs `tmux -L robotou args`; its output when it succeeded.
fn tmux(args: &[&str]) -> Option<String> {
    let out = Command::new("tmux")
        .args(["-L", SOCKET])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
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

    #[test]
    fn attaching_makes_the_session_when_needed_on_robotous_own_server() {
        let args = attach_args("robotou-x-1", Path::new("/p"), "/bin/bash");
        assert_eq!(
            args[..9].join(" "),
            "-u -L robotou new-session -A -s robotou-x-1 -c /p"
        );
        assert!(args.join(" ").contains("status off"));
    }

    #[test]
    fn without_the_server_sessions_are_kept_in_tmux_as_before() {
        // Tests never register the server: their executable is no robotou.
        let (program, args) = attach_command("robotou-x-1", Path::new("/p"), "/bin/sh");
        assert_eq!(program, "tmux");
        assert_eq!(args, attach_args("robotou-x-1", Path::new("/p"), "/bin/sh"));
        assert_eq!(available(), tmux_available());
    }
}

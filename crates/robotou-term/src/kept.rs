//! Local terminals kept running in tmux: each shell sub-tab is a tmux session on robotou's own
//! tmux server (`tmux -L robotou`, apart from the user's), so `detach` can leave it running and
//! the next start reattaches to it; `quit` ends it. Without tmux, shells run directly and end
//! with robotou, as before.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// The socket name of robotou's tmux server.
pub const SOCKET: &str = "robotou";

/// Whether `tmux` runs here (checked once). Never on Windows.
pub fn available() -> bool {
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

/// A tmux session name for the `n`th kept shell of the workspace at `root`: workspaces get
/// names of their own, so two of them never share a shell.
pub fn session_name(root: &Path, n: usize) -> String {
    // FNV-1a: stable across builds, unlike the standard hasher, so names stay meaningful.
    let mut hash: u32 = 0x811c_9dc5;
    for byte in root.to_string_lossy().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("robotou-{hash:08x}-{n}")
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
    session(name).is_some_and(|s| s.attached > 0)
}

/// Ends the session `name` (and what runs in it). Nothing when it is gone already.
pub fn end(name: &str) {
    let _ = tmux(&["kill-session", "-t", &format!("={name}")]);
}

/// The directory the shell of session `name` is in now.
pub fn current_dir(name: &str) -> Option<String> {
    session(name).map(|s| s.dir).filter(|dir| !dir.is_empty())
}

/// What tmux says about one session.
struct Session {
    attached: u32,
    dir: String,
}

/// The session called exactly `name`, from the list of them: asking tmux for a target instead
/// answers with another session on some versions when `name` is not there (yet).
fn session(name: &str) -> Option<Session> {
    let out = tmux(&[
        "list-sessions",
        "-F",
        "#{session_attached}\t#{session_name}\t#{pane_current_path}",
    ])?;
    out.lines().find_map(|line| {
        let mut parts = line.splitn(3, '\t');
        let (attached, found, dir) = (parts.next()?, parts.next()?, parts.next()?);
        (found == name).then(|| Session {
            attached: attached.parse().unwrap_or(0),
            dir: dir.to_string(),
        })
    })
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
}

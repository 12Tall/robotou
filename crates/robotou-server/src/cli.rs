//! `robotou server …`: the server's command line.

use std::path::PathBuf;
use std::time::Duration;

use robotou_core::t;

use crate::client::{no_server, other_version, Client};
use crate::place::Place;

/// How long a server with nothing to do waits before it exits.
pub const IDLE: Duration = Duration::from_secs(60);

/// The usage text.
pub fn usage() -> String {
    t!("usage: robotou server run | attach <name> [--cwd <folder>] [--shell <program>] | stdio | list | kill <name> | interrupt <name> | jobs | logs <job> [--follow] | stop | status | uninstall")
}

/// Runs `robotou server <args>`; the process's exit code.
pub fn main(args: &[String]) -> i32 {
    match run(args) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("robotou server: {message}");
            1
        }
    }
}

/// `--dir <folder>` anywhere in `args` picks another place than the user's.
fn place_and_rest(args: &[String]) -> Result<(Place, Vec<String>), String> {
    let mut rest = Vec::new();
    let mut dir: Option<PathBuf> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--dir" {
            dir = Some(iter.next().ok_or_else(usage)?.into());
        } else {
            rest.push(arg.clone());
        }
    }
    let place = match dir {
        Some(dir) => Place::at(dir),
        None => Place::user().map_err(|e| e.to_string())?,
    };
    Ok((place, rest))
}

fn option(rest: &[String], name: &str) -> Option<String> {
    rest.iter()
        .position(|a| a == name)
        .and_then(|i| rest.get(i + 1).cloned())
}

fn run(args: &[String]) -> Result<i32, String> {
    let (place, rest) = place_and_rest(args)?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    match rest.first().map(String::as_str) {
        Some("run") => match serve_with_keepers(&place, &exe) {
            Ok(()) => Ok(0),
            // Another one won the race to start: it serves.
            Err(crate::daemon::ServeError::AlreadyRunning) => Ok(0),
            Err(e) => Err(e.to_string()),
        },
        Some("attach") => {
            let name = rest
                .get(1)
                .filter(|n| !n.starts_with("--"))
                .ok_or_else(usage)?;
            let cwd = option(&rest, "--cwd").unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
            let shell = option(&rest, "--shell").unwrap_or_default();
            match crate::attach::attach(&place, &exe, name, &cwd, &shell) {
                Ok(crate::attach::Ending::Exited(code)) => Ok(i32::try_from(code).unwrap_or(1)),
                Ok(crate::attach::Ending::Detached) => Ok(0),
                Err(e) => Err(e.to_string()),
            }
        }
        Some("stdio") => {
            crate::stdio::relay(&place, &exe, std::io::stdin(), std::io::stdout())
                .map_err(|e| e.to_string())?;
            // The copy from standard input may still be waiting on it.
            std::process::exit(0)
        }
        Some("list") => {
            // The columns of `robotou_core::tmux::LIST_FORMAT`, so one reader reads both.
            for s in connect(&place)?.list().map_err(|e| e.to_string())? {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    s.clients, s.activity, s.command, s.name, s.dir
                );
            }
            Ok(0)
        }
        // The keeper of a job, started by the server (see `crate::jobs`).
        Some("keep") => {
            let id = rest.get(1).ok_or_else(usage)?;
            crate::jobs::keep(&place, id, None);
            Ok(0)
        }
        Some("jobs") => {
            // Read from the files, so it works with no server running too.
            for job in crate::jobs::list(&place, None).map_err(|e| e.to_string())? {
                let state = match (job.state, job.code) {
                    (crate::jobs::JobState::Ended, Some(code)) => format!("ended {code}"),
                    (state, _) => serde_json::to_string(&state)
                        .unwrap_or_default()
                        .trim_matches('"')
                        .to_string(),
                };
                println!("{}\t{}\t{}\t{}", job.id, state, job.name, job.workspace);
            }
            Ok(0)
        }
        Some("logs") => {
            use std::io::Write as _;
            let id = rest
                .get(1)
                .filter(|n| !n.starts_with("--"))
                .ok_or_else(usage)?;
            let follow = rest.iter().any(|a| a == "--follow");
            let mut stdout = std::io::stdout();
            let job = crate::jobs::follow(&place, id, 0, follow, |bytes| {
                stdout.write_all(bytes)?;
                stdout.flush()
            })
            .map_err(|e| e.to_string())?;
            Ok(job.code.map_or(0, |c| i32::try_from(c).unwrap_or(1)))
        }
        Some("kill") => {
            let name = rest.get(1).ok_or_else(usage)?;
            connect(&place)?.kill(name).map_err(|e| e.to_string())?;
            Ok(0)
        }
        Some("interrupt") => {
            let name = rest.get(1).ok_or_else(usage)?;
            connect(&place)?
                .interrupt(name)
                .map_err(|e| e.to_string())?;
            Ok(0)
        }
        Some("stop") => match Client::connect(&place) {
            Ok(client) => client.stop().map(|()| 0).map_err(|e| e.to_string()),
            Err(e) if no_server(&e) => Ok(0),
            Err(e) if other_version(&e).is_some_and(|v| v < crate::proto::VERSION) => {
                crate::legacy::stop(&place)
                    .map(|()| 0)
                    .map_err(|e| e.to_string())
            }
            Err(e) => Err(e.to_string()),
        },
        Some("status") => match Client::connect(&place) {
            Ok(client) => {
                let n = client.list().map_err(|e| e.to_string())?.len();
                println!("{}", t!("running: {n} sessions", n));
                Ok(0)
            }
            Err(e) if no_server(&e) => {
                println!("{}", t!("not running"));
                Ok(3)
            }
            Err(e) if other_version(&e).is_some_and(|v| v < crate::proto::VERSION) => {
                let n = crate::legacy::sessions(&place).map_err(|e| e.to_string())?;
                println!("{}", t!("an older server is running: {n} sessions", n));
                Ok(0)
            }
            Err(e) => Err(e.to_string()),
        },
        Some("uninstall") => uninstall(&place, &exe),
        _ => Err(usage()),
    }
}

/// Serves at `place`, starting jobs' keepers as `exe server keep`.
fn serve_with_keepers(
    place: &Place,
    exe: &std::path::Path,
) -> Result<(), crate::daemon::ServeError> {
    crate::jobs::use_keeper(exe.to_path_buf());
    crate::daemon::serve(place, IDLE, || {})
}

/// How an install names the robotou it replaced on a Windows host, where a running `.exe` can
/// be renamed but not removed (`robotou_remote::deploy::install`); `uninstall` removes them.
pub const REPLACED_PREFIX: &str = ".robotou.old-";

/// `robotou server uninstall`: stops the server (its sessions end), removes its folder and, when
/// this robotou is the one robotou installed on a host (`~/.robotou/bin`), this binary too.
fn uninstall(place: &Place, exe: &std::path::Path) -> Result<i32, String> {
    // Only a running server is asked: with none, nothing waits on a pipe.
    if crate::daemon::holds(place) {
        match Client::connect(place) {
            Ok(client) => client.stop().map_err(|e| e.to_string())?,
            Err(e) if no_server(&e) => {}
            Err(e) if other_version(&e).is_some() => {
                crate::legacy::stop(place).map_err(|e| e.to_string())?;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    // The server lets go of its folder as it ends.
    let since = std::time::Instant::now();
    while crate::daemon::holds(place) && since.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    match std::fs::remove_dir_all(place.dir()) {
        Ok(()) => println!("{}", t!("removed {path}", path = place.dir().display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(t!(
                "cannot remove {path}: {e}",
                path = place.dir().display(),
                e
            ))
        }
    }
    if installed_on_host(exe) {
        remove_replaced(exe);
    }
    // A running program's file can be removed on Unix; on Windows the line that ran this one
    // removes it once it has ended (`robotou_remote::deploy::uninstall_command`).
    if installed_on_host(exe) && !cfg!(windows) {
        std::fs::remove_file(exe)
            .map_err(|e| t!("cannot remove {path}: {e}", path = exe.display(), e))?;
        println!("{}", t!("removed {path}", path = exe.display()));
        // `~/.robotou/bin` and `~/.robotou`, when nothing else is in them.
        if let Some(bin) = exe.parent() {
            if std::fs::remove_dir(bin).is_ok() {
                if let Some(dot) = bin.parent() {
                    let _ = std::fs::remove_dir(dot);
                }
            }
        }
    }
    Ok(0)
}

/// Removes the robotou binaries an upgrade moved aside next to `exe`, waiting a little for the
/// server just stopped to let go of them. One a kept job still runs stays.
fn remove_replaced(exe: &std::path::Path) {
    let Some(bin) = exe.parent() else {
        return;
    };
    let since = std::time::Instant::now();
    loop {
        let left: Vec<_> = std::fs::read_dir(bin)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(REPLACED_PREFIX))
            .filter(|e| std::fs::remove_file(e.path()).is_err())
            .collect();
        if left.is_empty() || since.elapsed() > std::time::Duration::from_secs(10) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Whether `exe` is where robotou installs the server on a host: `<home>/.robotou/bin/robotou`.
fn installed_on_host(exe: &std::path::Path) -> bool {
    let name = exe.file_name().and_then(|n| n.to_str());
    let bin = exe.parent();
    let dot = bin.and_then(std::path::Path::parent);
    matches!(name, Some("robotou" | "robotou.exe"))
        && bin.and_then(|b| b.file_name()).is_some_and(|n| n == "bin")
        && dot
            .and_then(|d| d.file_name())
            .is_some_and(|n| n == ".robotou")
}

/// A connection to a server that must be running already.
fn connect(place: &Place) -> Result<Client, String> {
    Client::connect(place).map_err(|e| {
        if no_server(&e) {
            t!("not running")
        } else {
            e.to_string()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_host_install_removes_itself() {
        assert!(installed_on_host(std::path::Path::new(
            "/home/a/.robotou/bin/robotou"
        )));
        assert!(!installed_on_host(std::path::Path::new(
            "/usr/local/bin/robotou"
        )));
        assert!(!installed_on_host(std::path::Path::new(
            "/home/a/.cargo/bin/robotou"
        )));
    }

    #[test]
    fn uninstall_stops_the_server_and_removes_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place::at(dir.path().join("run"));
        let thread = {
            let place = place.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                crate::daemon::serve(&place, std::time::Duration::from_secs(600), move || {
                    let _ = tx.send(());
                })
            });
            rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            thread
        };
        let exe = dir.path().join("robotou");
        assert_eq!(uninstall(&place, &exe), Ok(0));
        assert!(!place.dir().exists());
        let start = std::time::Instant::now();
        while !thread.is_finished() {
            assert!(start.elapsed() < std::time::Duration::from_secs(20));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(uninstall(&place, &exe), Ok(0), "again: nothing to do");
    }
}

//! `robotou server …`: the server's command line.

use std::path::PathBuf;
use std::time::Duration;

use robotou_core::t;

use crate::client::{no_server, Client};
use crate::place::Place;

/// How long a server with nothing to do waits before it exits.
pub const IDLE: Duration = Duration::from_secs(60);

/// The usage text.
pub fn usage() -> String {
    t!("usage: robotou server run | attach <name> [--cwd <folder>] [--shell <program>] | list | kill <name> | stop | status")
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
        Some("run") => match crate::daemon::serve(&place, IDLE, || {}) {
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
        Some("kill") => {
            let name = rest.get(1).ok_or_else(usage)?;
            connect(&place)?.kill(name).map_err(|e| e.to_string())?;
            Ok(0)
        }
        Some("stop") => match Client::connect(&place) {
            Ok(mut client) => client.stop().map(|()| 0).map_err(|e| e.to_string()),
            Err(e) if no_server(&e) => Ok(0),
            Err(e) => Err(e.to_string()),
        },
        Some("status") => match Client::connect(&place) {
            Ok(mut client) => {
                let n = client.list().map_err(|e| e.to_string())?.len();
                println!("{}", t!("running: {n} sessions", n));
                Ok(0)
            }
            Err(e) if no_server(&e) => {
                println!("{}", t!("not running"));
                Ok(3)
            }
            Err(e) => Err(e.to_string()),
        },
        _ => Err(usage()),
    }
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

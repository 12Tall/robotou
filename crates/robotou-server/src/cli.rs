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
    t!("usage: robotou server run | attach <name> [--cwd <folder>] [--workspace <root>] [--shell <program>] | stdio | list | workspaces | labels | label <name> | watch-label <name> | kill <name> | interrupt <name> | jobs | logs <job> [--follow] | guard [set|setup|undo] | stop [--discard-drafts] | status | uninstall")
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

/// Removes the global `--dir <folder>` without touching the filesystem.
fn dir_and_rest(args: &[String]) -> Result<(Option<PathBuf>, Vec<String>), String> {
    let mut rest = Vec::new();
    let mut dir: Option<PathBuf> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--dir" {
            if dir.is_some() {
                return Err(usage());
            }
            dir = Some(iter.next().ok_or_else(usage)?.into());
        } else {
            rest.push(arg.clone());
        }
    }
    Ok((dir, rest))
}

/// `--dir <folder>` anywhere in `args` picks another place than the user's.
fn place_and_rest(args: &[String]) -> Result<(Place, Vec<String>), String> {
    let (dir, rest) = dir_and_rest(args)?;
    let place = match dir {
        Some(dir) => Place::at(dir),
        None => Place::user().map_err(|e| e.to_string())?,
    };
    Ok((place, rest))
}

/// Validates the server command line without opening files, sockets, or user directories.
pub fn validate_args(args: &[String]) -> Result<(), String> {
    let (_, rest) = dir_and_rest(args)?;
    let valid = match rest.first().map(String::as_str) {
        Some("stop") => rest.len() == 1 || rest == ["stop", "--discard-drafts"],
        Some(
            "run" | "stdio" | "list" | "workspaces" | "labels" | "jobs" | "status" | "uninstall",
        ) => rest.len() == 1,
        Some("kill" | "interrupt" | "keep" | "label" | "watch-label") => {
            rest.len() == 2 && !rest[1].starts_with("--")
        }
        Some("logs") => {
            rest.len() >= 2
                && !rest[1].starts_with("--")
                && match rest.get(2..) {
                    Some([]) => true,
                    Some([flag]) => flag == "--follow",
                    _ => false,
                }
        }
        Some("guard") => validate_guard_args(&rest[1..]),
        Some("attach") => {
            if rest.len() < 2 || rest[1].starts_with("--") {
                false
            } else {
                let mut seen = std::collections::HashSet::new();
                let mut index = 2;
                let mut valid = true;
                while index < rest.len() {
                    let flag = rest[index].as_str();
                    if matches!(flag, "--robotou-shell-integration" | "--robotou-pane") {
                        if !seen.insert(flag) {
                            valid = false;
                            break;
                        }
                        index += 1;
                    } else if rest.get(index + 1).is_some()
                        && (flag == "--robotou-history-exclude"
                            || (matches!(
                                flag,
                                "--cwd" | "--workspace" | "--shell" | "--robotou-attachment"
                            ) && seen.insert(flag)))
                    {
                        index += 2;
                    } else {
                        valid = false;
                        break;
                    }
                }
                valid
            }
        }
        _ => false,
    };
    valid.then_some(()).ok_or_else(usage)
}

/// Whether `args` is complete or can become valid solely by supplying trailing operands.
pub fn validate_args_prefix(args: &[String]) -> bool {
    if validate_args(args).is_ok() {
        return true;
    }
    let mut extended = args.to_vec();
    if extended.last().is_some_and(|arg| arg == "--dir") {
        extended.push("completion-value".into());
    }
    if dir_and_rest(&extended).is_ok_and(|(_, rest)| rest.is_empty()) {
        return true;
    }
    for _ in 0..2 {
        extended.push("completion-value".into());
        if validate_args(&extended).is_ok() {
            return true;
        }
    }
    false
}

fn option(rest: &[String], name: &str) -> Option<String> {
    rest.iter()
        .position(|a| a == name)
        .and_then(|i| rest.get(i + 1).cloned())
}

fn run(args: &[String]) -> Result<i32, String> {
    validate_args(args)?;
    let (place, rest) = place_and_rest(args)?;
    // Terminal commands must find the same daemon as a new SSH workspace.
    // Explicit lifecycle operations below still cover all running siblings.
    let place = if matches!(
        rest.first().map(String::as_str),
        Some(
            "attach"
                | "list"
                | "workspaces"
                | "labels"
                | "label"
                | "watch-label"
                | "kill"
                | "interrupt"
        )
    ) {
        crate::stdio::workspace_place(&place).map_err(|e| e.to_string())?
    } else {
        place
    };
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
            let integration = rest.iter().any(|arg| arg == "--robotou-shell-integration");
            let history_exclude = rest
                .windows(2)
                .filter(|pair| pair[0] == "--robotou-history-exclude")
                .map(|pair| pair[1].clone())
                .collect();
            let attachment =
                option(&rest, "--robotou-attachment").and_then(|value| value.parse::<u64>().ok());
            match crate::attach::relay(
                &place,
                &exe,
                name,
                &cwd,
                &shell,
                crate::client::AttachOptions {
                    workspace_root: option(&rest, "--workspace"),
                    agent_checkpoint: rest.iter().any(|arg| arg == "--robotou-pane"),
                    integration,
                    history_exclude,
                    attachment,
                    ..Default::default()
                },
            ) {
                Ok(crate::attach::Ending::Exited(code)) => Ok(i32::try_from(code).unwrap_or(1)),
                Ok(crate::attach::Ending::Detached) => Ok(0),
                Err(e) => Err(e.to_string()),
            }
        }
        Some("stdio") => {
            crate::stdio::relay(&place, &exe, std::io::stdin(), std::io::stdout())
                .map_err(|e| e.to_string())?;
            // The input copy may still be waiting when the server ended first.
            std::process::exit(0)
        }
        Some("workspaces") => {
            let inventory = connect(&place)?.workspaces().map_err(|e| e.to_string())?;
            println!(
                "{}",
                serde_json::to_string(&inventory).map_err(|e| e.to_string())?
            );
            Ok(0)
        }
        Some("labels") => {
            let client = connect(&place)?;
            if !client.can(crate::proto::CAN_SESSION_LABELS) {
                return Ok(4);
            }
            let sessions = client.list().map_err(|e| e.to_string())?;
            println!("robotou:labels-v1");
            for session in sessions {
                if !session.display_name.is_empty() && !session.name.chars().any(char::is_control) {
                    println!("{}\t{}", session.name, session.display_name);
                }
            }
            Ok(0)
        }
        Some("label") => {
            use std::io::{BufRead as _, Read as _};
            let name = rest.get(1).ok_or_else(usage)?;
            let client = connect(&place)?;
            if !client.can(crate::proto::CAN_SESSION_LABELS) {
                return Ok(4);
            }
            // Only a deliberate empty line resets a label. EOF or truncation must not clear it.
            let mut value = String::new();
            std::io::stdin()
                .lock()
                .take(260)
                .read_line(&mut value)
                .map_err(|e| e.to_string())?;
            let line = value.strip_suffix('\n').ok_or_else(usage)?;
            client
                .set_session_label(name, line.strip_suffix('\r').unwrap_or(line))
                .map_err(|e| e.to_string())?;
            Ok(0)
        }
        Some("watch-label") => {
            use std::io::Write as _;
            let client = connect(&place)?;
            if !client.can(crate::proto::CAN_SESSION_LABELS) {
                return Ok(4);
            }
            let channel = client
                .watch_session_label(rest.get(1).ok_or_else(usage)?)
                .map_err(|e| e.to_string())?;
            let mut out = std::io::stdout().lock();
            loop {
                let line = match channel.recv_timeout(Duration::from_secs(12)) {
                    Ok(Some(crate::ChannelEvent::Data(body))) => {
                        let label: String =
                            serde_json::from_slice(&body).map_err(|e| e.to_string())?;
                        format!("display\t{label}")
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => String::new(),
                    Err(e) => return Err(e.to_string()),
                    _ => break,
                };
                // An idle pipe still detects a disconnected SSH reader.
                if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                    break;
                }
            }
            let _ = channel.close();
            Ok(0)
        }
        Some("list") => {
            // Read by `robotou_core::sessions::parse_list`.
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
        Some("stop") => {
            // Each is asked, also when another cannot be stopped.
            let discard = rest.get(1).is_some_and(|arg| arg == "--discard-drafts");
            let mut stopped = stop(&place, discard);
            for beside in place.running_beside() {
                stopped = stopped.and(stop(&beside, discard));
            }
            stopped.map(|()| 0)
        }
        Some("status") => {
            let (lines, code) = status(&place)?;
            for line in lines {
                println!("{line}");
            }
            Ok(code)
        }
        Some("guard") => run_guard(&place, &rest[1..]),
        Some("uninstall") => uninstall(&place, &exe),
        _ => Err(usage()),
    }
}

/// Stops the server at `place`, if one runs; its sessions end.
fn stop(place: &Place, discard: bool) -> Result<(), String> {
    match Client::connect(place) {
        Ok(client) => client.stop_server(discard),
        Err(e) if no_server(&e) => Ok(()),
        Err(e) if other_version(&e).is_some_and(|v| v < crate::proto::VERSION) => {
            crate::legacy::stop(place)
        }
        Err(e) => Err(e),
    }
    .map_err(|e| e.to_string())
}

/// What `robotou server status` prints, and its exit code: 3 when no server runs.
fn status(place: &Place) -> Result<(Vec<String>, i32), String> {
    let mut lines = match Client::connect(place) {
        Ok(client) => {
            let n = client.list().map_err(|e| e.to_string())?.len();
            vec![t!("running: {n} sessions", n)]
        }
        Err(e) if no_server(&e) => Vec::new(),
        Err(e) if other_version(&e).is_some_and(|v| v < crate::proto::VERSION) => {
            let n = crate::legacy::sessions(place).map_err(|e| e.to_string())?;
            vec![t!("an older server is running: {n} sessions", n)]
        }
        Err(e) => return Err(e.to_string()),
    };
    for beside in place.running_beside() {
        let path = beside.dir().display();
        lines.push(t!("running beside an older server: {path}", path));
    }
    if lines.is_empty() {
        return Ok((vec![t!("not running")], 3));
    }
    Ok((lines, 0))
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

/// `robotou server uninstall`: stops the server (its sessions end) and any beside it, removes its
/// folder and, when this robotou is the one robotou installed on a host (`~/.robotou/bin`), this
/// binary too.
fn uninstall(place: &Place, exe: &std::path::Path) -> Result<i32, String> {
    // Only a running server is asked: with none, nothing waits on a pipe.
    let mut running = place.running_beside();
    if crate::daemon::holds(place) {
        running.push(place.clone());
    }
    for place in &running {
        stop(place, false)?;
    }
    // A server lets go of its folder as it ends.
    let since = std::time::Instant::now();
    while running.iter().any(crate::daemon::holds)
        && since.elapsed() < std::time::Duration::from_secs(10)
    {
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

fn validate_guard_args(args: &[String]) -> bool {
    match args.first().map(String::as_str) {
        None => true,
        Some("--json") => args.len() == 1,
        Some("set") => {
            let mut seen = std::collections::HashSet::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--mode" | "--memory" | "--tasks" | "--slice" => {
                        if args.get(i + 1).is_none() || !seen.insert(args[i].as_str()) {
                            return false;
                        }
                        i += 2;
                    }
                    "--protect" => {
                        if args.get(i + 1).is_none() {
                            return false;
                        }
                        i += 2;
                    }
                    "--clear-protect" | "--json" => {
                        if !seen.insert(args[i].as_str()) {
                            return false;
                        }
                        i += 1;
                    }
                    _ => return false,
                }
            }
            true
        }
        Some("setup") => {
            let mut seen = std::collections::HashSet::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--dry-run" | "--no-restart" => {
                        if !seen.insert(args[i].as_str()) {
                            return false;
                        }
                        i += 1;
                    }
                    "--protect" => {
                        if args.get(i + 1).is_none() {
                            return false;
                        }
                        i += 2;
                    }
                    _ => return false,
                }
            }
            true
        }
        Some("undo") => args.len() == 1 || (args.len() == 2 && args[1] == "--dry-run"),
        _ => false,
    }
}

fn collect_protect_flags(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--protect" {
            if let Some(val) = args.get(i + 1) {
                for item in val.split(',') {
                    let t = item.trim();
                    if !t.is_empty() {
                        out.push(t.to_string());
                    }
                }
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}

fn print_guard_status(
    status: &crate::resource_guard::ResourceGuardStatus,
    as_json: bool,
) -> Result<i32, String> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(status).map_err(|e| e.to_string())?
        );
    } else {
        print!("{}", crate::resource_guard::format_status_report(status));
    }
    Ok(0)
}

fn run_guard(place: &Place, args: &[String]) -> Result<i32, String> {
    match args.first().map(String::as_str) {
        None | Some("--json") => {
            let as_json = args.first().is_some_and(|a| a == "--json");
            let status = match Client::connect(place) {
                Ok(client) if client.supports_resource_guard() => client
                    .resource_guard()
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "resource guard unavailable".to_string())?,
                _ => crate::resource_guard::inspect_status(place.dir(), &[], false)
                    .map_err(|e| e.to_string())?,
            };
            print_guard_status(&status, as_json)
        }
        Some("set") => {
            let rest = &args[1..];
            let as_json = rest.iter().any(|a| a == "--json");
            let clear_protect = rest.iter().any(|a| a == "--clear-protect");
            let mut policy = match Client::connect(place) {
                Ok(client) if client.supports_resource_guard() => client
                    .resource_guard()
                    .map_err(|e| e.to_string())?
                    .map(|s| s.policy)
                    .unwrap_or_default(),
                _ => crate::resource_guard::load_policy(place.dir())
                    .map_err(|e| e.to_string())?
                    .unwrap_or_default(),
            };
            if let Some(v) = option(rest, "--mode") {
                policy.mode = Some(v);
            }
            if let Some(v) = option(rest, "--memory") {
                policy.memory_max = Some(v);
            }
            if let Some(v) = option(rest, "--tasks") {
                policy.tasks_max = Some(v);
            }
            if let Some(v) = option(rest, "--slice") {
                policy.slice = Some(v);
            }
            if clear_protect {
                policy.protected_services.clear();
            }
            let added = collect_protect_flags(rest);
            if !added.is_empty() {
                policy.protected_services.extend(added);
            }
            let status = match Client::connect(place) {
                Ok(client) if client.supports_resource_guard() => client
                    .set_resource_guard(&policy)
                    .map_err(|e| e.to_string())?,
                _ => {
                    crate::resource_guard::save_policy(place.dir(), &policy)
                        .map_err(|e| e.to_string())?;
                    crate::resource_guard::inspect_status(place.dir(), &[], false)
                        .map_err(|e| e.to_string())?
                }
            };
            print_guard_status(&status, as_json)
        }
        Some("setup") => {
            let rest = &args[1..];
            let dry_run = rest.iter().any(|a| a == "--dry-run");
            let no_restart = rest.iter().any(|a| a == "--no-restart");
            let extras = collect_protect_flags(rest);
            let (_, out) = crate::resource_guard::apply_host_guard_setup(
                place.dir(),
                &extras,
                dry_run,
                no_restart,
            )
            .map_err(|e| e.to_string())?;
            print!("{out}");
            Ok(0)
        }
        Some("undo") => {
            let dry_run = args.get(1).is_some_and(|a| a == "--dry-run");
            let out =
                crate::resource_guard::undo_host_guard_setup(dry_run).map_err(|e| e.to_string())?;
            println!("{out}");
            Ok(0)
        }
        _ => Err(usage()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_uses_the_servers_real_operand_order() {
        let valid = |args: &[&str]| {
            validate_args(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>()).is_ok()
        };
        assert!(valid(&[
            "attach", "term", "--cwd", "/tmp", "--shell", "/bin/sh"
        ]));
        assert!(valid(&["workspaces"]));
        assert!(!valid(&["workspaces", "extra"]));
        assert!(valid(&["attach", "t", "--workspace", "/project"]));
        assert!(!valid(&["attach", "t", "--workspace"]));
        assert!(!valid(&[
            "attach",
            "t",
            "--workspace",
            "/a",
            "--workspace",
            "/b"
        ]));
        assert!(valid(&["logs", "job-1", "--follow"]));
        assert!(!valid(&["attach", "--cwd", "/tmp", "term"]));
        assert!(!valid(&["logs", "--follow", "job-1"]));
        assert!(validate_args_prefix(&["attach".into()]));
        assert!(validate_args_prefix(&[
            "attach".into(),
            "term".into(),
            "--shell".into()
        ]));
    }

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

    fn serve(place: &Place) {
        let place = place.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            crate::daemon::serve(&place, Duration::from_secs(600), move || {
                let _ = tx.send(());
            })
        });
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
    }

    fn wait_for_end(place: &Place) {
        let start = std::time::Instant::now();
        while crate::daemon::holds(place) {
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn status_and_stop_know_a_server_beside_another() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place::at(dir.path().join("run"));
        let args = |what: &str| {
            let dir = place.dir().to_string_lossy().into_owned();
            [what.to_string(), "--dir".into(), dir]
        };
        assert_eq!(status(&place).unwrap().1, 3);
        serve(&place);
        assert_eq!(status(&place).unwrap().0.len(), 1);
        serve(&place.beside());
        let (lines, code) = status(&place).unwrap();
        assert_eq!((lines.len(), code), (2, 0), "{lines:?}");
        assert!(lines[1].contains("beside-"), "{lines:?}");
        assert_eq!(run(&args("stop")), Ok(0));
        wait_for_end(&place);
        wait_for_end(&place.beside());
        assert_eq!(status(&place).unwrap().1, 3);

        // The older one is gone already.
        serve(&place.beside());
        assert_eq!(status(&place).unwrap().1, 0);
        assert_eq!(run(&args("stop")), Ok(0));
        wait_for_end(&place.beside());
    }

    #[test]
    fn uninstall_stops_the_servers_and_removes_their_folder() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place::at(dir.path().join("run"));
        serve(&place);
        serve(&place.beside());
        let exe = dir.path().join("robotou");
        assert_eq!(uninstall(&place, &exe), Ok(0));
        assert!(!place.dir().exists());
        assert_eq!(uninstall(&place, &exe), Ok(0), "again: nothing to do");
    }
}

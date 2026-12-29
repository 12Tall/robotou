//! robotou: a terminal workspace for coding, agents and SQL.

mod addons;
mod agent;
mod agent_personal;
mod agent_remote;
mod agent_tools;
mod app;
mod autostart;
mod calendar;
#[cfg(feature = "desktop")]
mod capture;
mod changes;
mod cmdbar;
mod completions;
mod confirm;
#[cfg(target_os = "linux")]
mod connections;
mod contacts;
mod context_menu;
mod debug;
mod desk;
#[cfg(feature = "desktop")]
mod desktop;
mod device_sessions;
#[cfg(any(target_os = "linux", windows))]
mod drafts;
mod file_actions;
#[allow(dead_code, unused_imports)]
mod file_web;
mod find_files;
mod hintbar;
mod host_metrics;
mod information;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod instance;
mod jobs;
mod key_prefix;
mod live;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod live_ipc;
mod logging;
mod lsp;
mod memo;
mod mentions;
mod menubar;
mod modes;
mod mouse;
mod notices;
mod palette;
mod palette_view;
mod panes;
mod persist;
mod personal;
mod plugin_requests;
mod plugins;
mod ports;
mod preview;
mod project;
mod publication_gate;
mod remote;
mod remote_dirs;
mod remote_file_ops;
mod remote_files;
mod remote_layout;
mod remote_server;
mod replace_files;
#[cfg(any(target_os = "linux", windows))]
mod resident;
mod run;
mod ssh_password;
mod statusbar;
mod sync_hub;
mod term_sessions;
mod term_setup;
mod todo;
mod tooltip;
mod transfer;
mod transfer_confirm;
mod ui;
mod update;
mod update_box;
#[allow(dead_code)]
mod web_local;
#[cfg(feature = "desktop")]
mod webview;
mod workspaces;

#[cfg(test)]
mod agent_tests;
#[cfg(test)]
mod debug_tests;
#[cfg(test)]
mod i18n_tests;
#[cfg(test)]
mod lsp_tests;
#[cfg(test)]
mod otp_tests;
#[cfg(test)]
mod plugin_tests;
mod quark;
#[cfg(test)]
mod remote_tests;
#[cfg(test)]
mod sql_tests;
#[cfg(test)]
mod test_temp;
#[cfg(test)]
mod tests;
mod usb;
#[cfg(test)]
mod usb_messages;
#[cfg(test)]
#[path = "../build/windows_icon.rs"]
mod windows_icon_build_tests;

use std::io::IsTerminal as _;

use anyhow::{bail, Context as _, Result};
use robotou_core::session::session_path;
use robotou_core::t;

const USAGE: &str = "usage: robotou [<folder>] [--session <name>] [--fresh] [--wait] [--version]
       robotou --resident [<folder>] [--session <name>] [--fresh]   (Linux/Windows)
       robotou --resume | --resident-status                       (Linux/Windows)
       robotou --outlook-client | --outlook-sync | --outlook-diagnose
       robotou update [--check] [--force] [--preview | --from <archive>]
       robotou collab <name> <folder|user@host:/folder> <relative-file|--resume> [--device <label>]
       robotou session list [--json]
       robotou session rename <old> <new>
       robotou session delete <name>
       robotou session prune [--json] [--yes]
       robotou completions bash|zsh|fish|powershell|install [shell]
       robotou server run|attach|list|workspaces|kill|restart|stop|status

  <folder>          open this folder, with its own session (default: the last workspace)
  --session <name>  session to load and save
  ROBOTOU_DISPLAY   gui or tui to override automatic desktop selection
  --wait            keep the desktop window attached to this terminal
  --fresh           ignore the saved session and start a new workspace
  --resident        start a persistent workspace; Ctrl+Alt+D detaches the display
  --resume          reconnect to this profile's persistent workspace
  --resident-status show whether a display is attached
  --version         print the version and exit
  --outlook-client   set or clear the default Outlook application ID
  --outlook-sync     review and sync the primary Outlook calendar (interactive)
  --outlook-diagnose inspect skipped Outlook events (read-only)
  update            install the latest stable release over this one
    --check         only say whether there is a newer one
    --preview       use the latest compatible preview for this command only
    --force         install it even over a local build, or the same build
    --from <archive>  install a release archive copied here (no internet); checked
                    against the SHA256SUMS beside it when there is one
  collab            edit a shared host draft; --resume opens the last host-accepted edit
  session           list, rename, delete or prune saved sessions and workspaces
    --json           machine-readable output for list and prune
    --yes            delete the currently eligible prune candidates
  completions       print or install shell completion
  server            the server that keeps terminals running (started when needed);
                    `robotou server` alone lists its commands";

/// Text shown by `robotou --version`: with the commit when a release built it,
/// `robotou 0.1.0 (7248187)`.
fn version_line() -> String {
    match update::BUILD_COMMIT {
        Some(commit) => format!(
            "robotou {} ({})",
            env!("CARGO_PKG_VERSION"),
            &commit[..commit.len().min(7)]
        ),
        None => format!("robotou {}", env!("CARGO_PKG_VERSION")),
    }
}

/// The art is as wide as its widest line; a narrower terminal gets the version line alone.
fn version_output(terminal: bool, color: bool, width: Option<u16>) -> String {
    let mut output = version_line();
    let art_width = robotou_core::branding::CARROT_ART
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0);
    if !terminal || width.is_some_and(|width| usize::from(width) < art_width) {
        return output;
    }
    output.push('\n');
    if color {
        output.push_str(&robotou_core::branding::carrot_ansi());
    } else {
        output.push_str(&robotou_core::branding::carrot_text());
    }
    output
}

#[derive(Debug, PartialEq, Eq)]
struct Options {
    /// The session named with `--session`.
    session: Option<String>,
    /// The workspace operand to open, classified only after grammar parsing.
    workspace: Option<String>,
    fresh: bool,
    wait: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorkspaceOperand {
    Local(String),
    Remote { target: String, root: String },
}

/// Which kind of start the command line asks for.
fn start_request(
    workspace: Option<&WorkspaceOperand>,
    session: Option<&str>,
) -> workspaces::StartRequest {
    match (workspace, session) {
        (None, None) => workspaces::StartRequest::Plain,
        (Some(WorkspaceOperand::Remote { .. }), None) => workspaces::StartRequest::RemoteOperand,
        _ => workspaces::StartRequest::Named,
    }
}

fn workspace_operand_with(
    text: &str,
    exists: impl FnOnce(&std::path::Path) -> bool,
) -> WorkspaceOperand {
    let local = std::path::Path::new(text);
    let bytes = text.as_bytes();
    let windows_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let unc = text.starts_with("\\\\") || text.starts_with("//");
    if exists(local) || windows_drive || unc {
        return WorkspaceOperand::Local(text.to_string());
    }
    let bracket = text
        .find('[')
        .filter(|at| *at == 0 || text.as_bytes().get(at.wrapping_sub(1)) == Some(&b'@'));
    let split = bracket
        .and_then(|open| text[open + 1..].find("]:").map(|end| open + 1 + end + 1))
        .map(|colon| (&text[..colon], &text[colon + 1..]))
        .or_else(|| {
            let (target, root) = text.split_once(':')?;
            (!target.contains(['/', '\\'])).then_some((target, root))
        });
    if let Some((target, root)) = split {
        if robotou_remote::ssh::check_destination(target).is_ok() {
            return WorkspaceOperand::Remote {
                target: target.to_string(),
                root: if root.is_empty() {
                    "~/".into()
                } else {
                    root.into()
                },
            };
        }
    }
    WorkspaceOperand::Local(text.to_string())
}

fn workspace_operand(text: &str) -> WorkspaceOperand {
    workspace_operand_with(text, std::path::Path::exists)
}

#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Run(Options),
    #[cfg(any(target_os = "linux", windows))]
    Resident(Options),
    #[cfg(any(target_os = "linux", windows))]
    Resume,
    #[cfg(any(target_os = "linux", windows))]
    ResidentStatus,
    Session(SessionCommand),
    Outlook(calendar::Outlook),
    Collab {
        name: String,
        folder: String,
        path: String,
        device: Option<String>,
    },
    Update {
        check: bool,
        force: bool,
        preview: bool,
        /// A release archive copied here, installed without internet.
        from: Option<std::path::PathBuf>,
    },
    Completions(Vec<String>),
    Complete(Vec<String>),
    Help,
    Version,
}

#[derive(Debug, PartialEq, Eq)]
enum SessionCommand {
    List { json: bool },
    Rename { old: String, new: String },
    Delete { name: String },
    Prune { json: bool, yes: bool },
}

/// Parses only command grammar. It never classifies workspace operands or queries the terminal.
fn parse_grammar<I: IntoIterator<Item = String>>(args: I) -> Result<Parsed, String> {
    let mut opts = Options {
        session: None,
        workspace: None,
        wait: false,
        fresh: false,
    };
    let mut iter = args.into_iter().peekable();
    if iter.peek().is_some_and(|a| a == "completions") {
        iter.next();
        return Ok(Parsed::Completions(iter.collect()));
    }
    if iter.peek().is_some_and(|a| a == "__complete") {
        iter.next();
        return Ok(Parsed::Complete(iter.collect()));
    }
    if iter.peek().is_some_and(|a| a == "collab") {
        iter.next();
        let rest: Vec<_> = iter.collect();
        return match rest.as_slice() {
            [flag] if matches!(flag.as_str(), "-h" | "--help") => Ok(Parsed::Help),
            [name, folder, path, tail @ ..]
                if !name.starts_with('-')
                    && !folder.starts_with('-')
                    && (!path.starts_with('-') || path == "--resume")
                    && !folder.is_empty()
                    && !path.is_empty() =>
            {
                let device = match tail {
                    [] => None,
                    [flag, label] if flag == "--device" && !label.is_empty() => Some(label.clone()),
                    _ => return Err(USAGE.into()),
                };
                Ok(Parsed::Collab {
                    name: name.clone(),
                    folder: folder.clone(),
                    path: path.clone(),
                    device,
                })
            }
            _ => Err(USAGE.into()),
        };
    }
    if iter.peek().is_some_and(|a| a == "session") {
        iter.next();
        let command = iter
            .next()
            .ok_or_else(|| format!("{}\n{USAGE}", t!("session needs a command")))?;
        let rest: Vec<String> = iter.collect();
        if rest.as_slice() == ["--help"] || rest.as_slice() == ["-h"] {
            return Ok(Parsed::Help);
        }
        let parsed = match command.as_str() {
            "list" => {
                let json = match rest.as_slice() {
                    [] => false,
                    [flag] if flag == "--json" => true,
                    _ => {
                        return Err(format!(
                            "{}\n{USAGE}",
                            t!("invalid session command arguments")
                        ))
                    }
                };
                SessionCommand::List { json }
            }
            "prune" => {
                let json = rest.iter().any(|arg| arg == "--json");
                let yes = rest.iter().any(|arg| arg == "--yes");
                if rest.iter().any(|arg| arg != "--json" && arg != "--yes")
                    || rest.iter().filter(|arg| *arg == "--json").count() > 1
                    || rest.iter().filter(|arg| *arg == "--yes").count() > 1
                {
                    return Err(format!(
                        "{}\n{USAGE}",
                        t!("invalid session command arguments")
                    ));
                }
                SessionCommand::Prune { json, yes }
            }
            "rename" => match rest.as_slice() {
                [old, new] if !old.starts_with('-') && !new.starts_with('-') => {
                    SessionCommand::Rename {
                        old: old.clone(),
                        new: new.clone(),
                    }
                }
                _ => {
                    return Err(format!(
                        "{}\n{USAGE}",
                        t!("usage: robotou session rename <old> <new>")
                    ))
                }
            },
            "delete" => match rest.as_slice() {
                [name] if !name.starts_with('-') => SessionCommand::Delete { name: name.clone() },
                _ => {
                    return Err(format!(
                        "{}\n{USAGE}",
                        t!("usage: robotou session delete <name>")
                    ))
                }
            },
            "-h" | "--help" => return Ok(Parsed::Help),
            _ => {
                return Err(format!(
                    "{}\n{USAGE}",
                    t!("unknown session command: {command}", command)
                ))
            }
        };
        return Ok(Parsed::Session(parsed));
    }
    if iter.peek().is_some_and(|a| a == "update") {
        iter.next();
        let (mut check, mut force, mut preview, mut from) = (false, false, false, None);
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--check" if !check => check = true,
                "--force" if !force => force = true,
                "--preview" if !preview => preview = true,
                "--from" if from.is_none() => match iter.next() {
                    Some(path) if path == "--preview" => {
                        return Err(t!("--preview cannot be combined with --from"))
                    }
                    Some(path) => from = Some(std::path::PathBuf::from(path)),
                    None => return Err(format!("{}\n{USAGE}", t!("--from needs an archive"))),
                },
                "-h" | "--help"
                    if !check && !force && !preview && from.is_none() && iter.peek().is_none() =>
                {
                    return Ok(Parsed::Help);
                }
                other => {
                    return Err(format!(
                        "{}\n{USAGE}",
                        t!("unknown argument: {other}", other)
                    ))
                }
            }
        }
        if preview && from.is_some() {
            return Err(t!("--preview cannot be combined with --from"));
        }
        return Ok(Parsed::Update {
            check,
            force,
            preview,
            from,
        });
    }
    #[cfg(any(target_os = "linux", windows))]
    let resident = match iter.peek().map(String::as_str) {
        Some("--resume" | "--resident-status") => {
            let command = iter.next().expect("peeked above");
            if iter.next().is_some() {
                return Err(format!("{command} takes no arguments"));
            }
            return Ok(if command == "--resume" {
                Parsed::Resume
            } else {
                Parsed::ResidentStatus
            });
        }
        Some("--resident") => {
            iter.next();
            true
        }
        _ => false,
    };
    #[cfg(not(any(target_os = "linux", windows)))]
    let resident = false;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--outlook-sync" | "--outlook-client" | "--outlook-diagnose" | "--version" | "-V"
                if !resident
                    && !opts.fresh
                    && opts.session.is_none()
                    && opts.workspace.is_none()
                    && iter.peek().is_none() =>
            {
                return Ok(match arg.as_str() {
                    "--outlook-client" => Parsed::Outlook(calendar::Outlook::Client),
                    "--outlook-sync" => Parsed::Outlook(calendar::Outlook::Sync),
                    "--outlook-diagnose" => Parsed::Outlook(calendar::Outlook::Diagnose),
                    _ => Parsed::Version,
                });
            }
            "-h" | "--help"
                if !opts.fresh
                    && opts.session.is_none()
                    && opts.workspace.is_none()
                    && iter.peek().is_none() =>
            {
                return Ok(Parsed::Help);
            }
            "--wait" if !opts.wait => opts.wait = true,
            "--fresh" if !opts.fresh => opts.fresh = true,
            "--session" if opts.session.is_none() => {
                opts.session = Some(iter.next().ok_or_else(|| t!("--session needs a name"))?);
            }
            other if !other.starts_with('-') && opts.workspace.is_none() => {
                opts.workspace = Some(other.to_string());
            }
            other => {
                return Err(format!(
                    "{}\n{USAGE}",
                    t!("unknown argument: {other}", other)
                ))
            }
        }
    }
    #[cfg(any(target_os = "linux", windows))]
    if resident {
        return Ok(Parsed::Resident(opts));
    }
    Ok(Parsed::Run(opts))
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Parsed, String> {
    parse_grammar(args)
}

/// Colour on standard output: not asked off (`NO_COLOR`, `TERM=dumb`), and on Windows only
/// where the console takes ANSI sequences.
fn ansi_colour_ok() -> bool {
    let asked_off = std::env::var_os("NO_COLOR").is_some()
        || std::env::var_os("TERM").is_some_and(|term| term == "dumb");
    #[cfg(windows)]
    let console_takes_ansi = ratatui::crossterm::ansi_support::supports_ansi();
    #[cfg(not(windows))]
    let console_takes_ansi = true;
    !asked_off && console_takes_ansi
}

/// The window title's workspace name: the last part of the workspace's own path (on the host
/// for a remote workspace, not its local mirror), without control characters.
fn workspace_title(place: &workspaces::Place) -> String {
    let label = match place {
        workspaces::Place::Local(root) => root
            .file_name()
            .filter(|name| !name.is_empty())
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into_owned(),
        workspaces::Place::Remote { root, .. } => root
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(root.as_str())
            .to_string(),
    };
    let clean: String = label
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    if clean.is_empty() {
        "workspace".to_string()
    } else {
        clean
    }
}

fn run_session_cli(command: SessionCommand) -> Result<()> {
    match command {
        SessionCommand::List { json } => {
            let sessions: Vec<workspaces::SessionMetadata> = workspaces::session_metadata()
                .into_iter()
                .collect::<Result<Vec<_>>>()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&sessions)?);
            } else if sessions.is_empty() {
                println!("{}", t!("No saved sessions."));
            } else {
                println!(
                    "{:<24} {:>8} {:>7} {:>10}  {}",
                    t!("NAME"),
                    t!("PANES"),
                    t!("FILES"),
                    t!("AGE"),
                    t!("WORKSPACE")
                );
                for session in sessions {
                    let workspace = match (
                        &session.remote_target,
                        &session.remote_root,
                        &session.local_root,
                    ) {
                        (Some(target), Some(root), _) => format!("{target}:{root}"),
                        (_, _, Some(root)) if session.missing_local_root => {
                            format!("{} ({})", root.display(), t!("missing"))
                        }
                        (_, _, Some(root)) => root.display().to_string(),
                        _ => "-".into(),
                    };
                    println!(
                        "{:<24} {:>8} {:>7} {:>9}s  {}",
                        session.name,
                        session.pane_count,
                        session.file_count,
                        session.saved_age().as_secs(),
                        workspace
                    );
                }
            }
        }
        SessionCommand::Rename { old, new } => {
            workspaces::rename_session(&old, &new)?;
            println!("{}", t!("session {old} renamed to {new}", old, new));
        }
        SessionCommand::Delete { name } => {
            workspaces::delete_session(&name)?;
            println!("{}", t!("session {name} deleted", name));
        }
        SessionCommand::Prune { json, yes } => {
            if !yes {
                let plan = workspaces::prune_plan()?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&plan)?);
                } else if plan.is_empty() {
                    println!("{}", t!("No missing workspaces to prune."));
                } else {
                    println!("{}", t!("The following workspaces would be pruned:"));
                    for item in plan.labels() {
                        println!("  {item}");
                    }
                    println!("{}", t!("Run again with --yes to delete them."));
                }
            } else {
                let result = workspaces::prune_current_workspaces()?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                } else {
                    println!(
                        "{}",
                        t!(
                            "pruned {recent} recent workspace(s) and {sessions} folder session(s)",
                            recent = result.recent_removed,
                            sessions = result.sessions_removed
                        )
                    );
                }
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "jx-lsp") {
        return jx_lsp::run(&args[1..]).map_err(anyhow::Error::msg);
    }
    #[cfg(all(feature = "desktop", target_os = "linux"))]
    if args.len() == 1 && args[0] == "__background_file" {
        return desktop::choose_background();
    }
    #[cfg(target_os = "linux")]
    if args == ["--version", "--quark-workspace"] {
        println!("__quark_workspace_v1");
        return Ok(());
    }
    #[cfg(feature = "desktop")]
    match args.first().map(String::as_str) {
        #[cfg(target_os = "linux")]
        Some("__media_v1") if args.len() == 1 => return preview::media::helper(),
        Some("__render_v1") => return webview::render(&args[1..]),
        Some("__memo_v1") if args.len() == 1 => return webview::editor::run(),
        _ => {}
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "__quark_workspace_v1" {
        return quark::mount::workspace_helper().map_err(Into::into);
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 && args[0] == "__ssh_route_v1" {
        if robotou_remote::route::helper().is_err() {
            eprintln!("robotou-route-unreachable");
            std::process::exit(1);
        }
        return Ok(());
    }
    #[cfg(windows)]
    if args.first().is_some_and(|arg| arg == "__preview_window_v1") {
        anyhow::ensure!(args.len() == 2, "invalid window helper arguments");
        return preview::run_windows(&args[1]);
    }
    if args.first().is_some_and(|arg| {
        matches!(
            arg.as_str(),
            "__quark_mount_v1" | "__quark_mount_rw_v2" | "__quark_shared_rw_v3"
        )
    }) {
        anyhow::ensure!(args.len() == 1, "invalid Quark helper arguments");
        return quark::mount::helper(
            args[0] != "__quark_mount_v1",
            args[0] == "__quark_shared_rw_v3",
        )
        .map_err(Into::into);
    }
    #[cfg(target_os = "linux")]
    if args.len() == 1 {
        match args[0].as_str() {
            "__usb-drive-v1" => return quark::mount::usb_drive().map_err(Into::into),
            "__usb-serial-v1" => return usb::share::serial_helper().map_err(Into::into),
            _ => {}
        }
    }
    // Reserved USB helpers are dispatched before askpass or any ordinary startup work. A
    // malformed reserved invocation is still consumed here and never becomes a workspace path.
    if let Some(result) = robotou_usb::helper::dispatch_internal(&args) {
        match result {
            Ok(reply) => println!("{}", serde_json::to_string(&reply)?),
            Err(error) => {
                eprintln!("{}", serde_json::to_string(&error)?);
                std::process::exit(2);
            }
        }
        return Ok(());
    }
    // Started by `ssh` to ask for a host's password (see `robotou_remote::askpass`).
    if let Some(code) = robotou_remote::askpass::help() {
        std::process::exit(code);
    }
    // Completion must not wait for ordinary startup configuration or start any daemon.
    if args.first().is_some_and(|a| a == "__complete") {
        completions::hidden(&args[1..]);
        return Ok(());
    }
    if args.first().is_some_and(|a| a == "server") && args.get(1).is_some_and(|a| a == "delta-v1") {
        return robotou_remote::deploy::serve_delta(&args[2..]).map_err(Into::into);
    }
    // Messages of the command line are in robotou's language too.
    persist::set_language(&persist::user_config_text());
    // `robotou server …`: the server that keeps terminals running (see `robotou_server`).
    if args.first().is_some_and(|a| a == "server") {
        std::process::exit(robotou_server::cli::main(&args[1..]));
    }
    #[cfg(any(target_os = "linux", windows))]
    if args
        .first()
        .is_some_and(|arg| arg == resident::popout::FLAG)
    {
        return resident::popout::client(&args[1..]);
    }
    #[cfg(any(target_os = "linux", windows))]
    if args.first().is_some_and(|arg| arg == resident::WORKER) {
        return resident::worker(&args[1..]);
    }
    let opts = match parse_args(args.iter().cloned()) {
        Ok(Parsed::Run(opts)) => opts,
        #[cfg(any(target_os = "linux", windows))]
        Ok(Parsed::Resident(_)) => return resident::launch(&args),
        #[cfg(any(target_os = "linux", windows))]
        Ok(Parsed::Resume) => return resident::connect(true),
        #[cfg(any(target_os = "linux", windows))]
        Ok(Parsed::ResidentStatus) => return resident::connect(false),
        Ok(Parsed::Help) => {
            println!("{USAGE}");
            return Ok(());
        }
        Ok(Parsed::Version) => {
            let terminal = std::io::stdout().is_terminal();
            let color = terminal && ansi_colour_ok();
            let width = ratatui::crossterm::terminal::size()
                .ok()
                .map(|(columns, _)| columns);
            println!("{}", version_output(terminal, color, width));
            return Ok(());
        }
        Ok(Parsed::Collab {
            name,
            folder,
            path,
            device,
        }) => {
            return live::join(&name, &folder, path, device);
        }
        Ok(Parsed::Outlook(command)) => return calendar::outlook_sync(command),
        Ok(Parsed::Session(command)) => {
            if let Err(message) = run_session_cli(command) {
                eprintln!("{message:#}");
                std::process::exit(2);
            }
            return Ok(());
        }
        Ok(Parsed::Update {
            check,
            from: Some(archive),
            ..
        }) => {
            let exe = std::env::current_exe().context(t!("cannot tell where this robotou is"))?;
            return update::install_from(&archive, &exe, check, &mut |line| println!("{line}"));
        }
        Ok(Parsed::Update {
            check,
            force,
            preview,
            from: None,
        }) => {
            return update::run(check, force, preview, &mut |line| println!("{line}"));
        }
        Ok(Parsed::Completions(args)) => {
            if let Err(message) = completions::command(&args) {
                eprintln!("{message}");
                std::process::exit(2);
            }
            return Ok(());
        }
        Ok(Parsed::Complete(args)) => {
            completions::hidden(&args);
            return Ok(());
        }
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    #[cfg(feature = "desktop")]
    if !opts.wait
        && desktop::wanted()
        && (std::io::stdin().is_terminal()
            || std::io::stdout().is_terminal()
            || std::io::stderr().is_terminal())
    {
        use std::process::{Command, Stdio};
        if let Some(WorkspaceOperand::Local(folder)) =
            opts.workspace.as_deref().map(workspace_operand)
        {
            anyhow::ensure!(
                opts.session.is_none(),
                "{}",
                t!("give a folder or --session, not both")
            );
            let folder = workspaces::expand(&folder);
            anyhow::ensure!(
                folder.is_dir(),
                "{}",
                t!("{folder} is not a folder", folder = folder.display())
            );
        }
        if let Some(name) = &opts.session {
            workspaces::validate_named_session(name)?;
        }
        let mut child = Command::new(std::env::current_exe()?);
        child
            .arg("--wait")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(if std::io::stderr().is_terminal() {
                Stdio::inherit()
            } else {
                Stdio::null()
            });
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            child.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            child.creation_flags(0x0000_0008 | 0x0000_0200); // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        }
        let mut child = child.spawn()?;
        // Report immediate display/initialization failures without waiting for window close.
        for _ in 0..10 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            if let Some(status) = child.try_wait()? {
                anyhow::ensure!(status.success(), "robotou: {status}");
                break;
            }
        }
        return Ok(());
    }
    start(
        opts,
        #[cfg(any(target_os = "linux", windows))]
        None,
    )
}

fn start(
    opts: Options,
    #[cfg(any(target_os = "linux", windows))] owner: Option<&mut resident::Owner>,
) -> Result<()> {
    let mut local_link = None;
    if let Ok(exe) = std::env::current_exe() {
        robotou_term::kept::use_server(exe.clone());
        let link = std::sync::Arc::new(robotou_remote::HostLink::local(&exe));
        robotou_git::use_local_host(std::sync::Arc::new(
            robotou_remote::git::LocalServerGit::new(std::sync::Arc::clone(&link)),
        ));
        let files = std::sync::Arc::clone(&link);
        robotou_files::use_local_files(move |root| {
            let link = std::sync::Arc::clone(&files);
            std::sync::Arc::new(robotou_remote::server_files::ServerFiles::here(link, root))
        });
        robotou_editor::buffer::use_files(std::sync::Arc::new(
            robotou_remote::server_files::HereFiles::new(std::sync::Arc::clone(&link)),
        ));
        local_link = Some(link);
    }
    // Classifying an operand can touch the filesystem, so it happens only after grammar parsing.
    let workspace = opts.workspace.as_deref().map(workspace_operand);
    let initial_remote = match &workspace {
        Some(WorkspaceOperand::Remote { target, root }) => Some((target.clone(), root.clone())),
        _ => None,
    };
    let mut next = match (&workspace, &opts.session) {
        (Some(WorkspaceOperand::Local(_)), Some(_)) => {
            bail!(t!("give a folder or --session, not both"))
        }
        (Some(WorkspaceOperand::Local(folder)), None) => {
            local_folder_switch(&workspaces::expand(folder), opts.fresh)?
        }
        (Some(WorkspaceOperand::Remote { .. }), None) => {
            let folder = std::env::current_dir()
                .and_then(std::fs::canonicalize)
                .map_err(|_| anyhow::anyhow!(t!("cannot tell the current folder")))?;
            workspaces::Switch {
                session: workspaces::session_for_folder(&folder),
                lock: None,
                folder: Some(folder),
                fresh: opts.fresh,
                recent_remote: None,
            }
        }
        (Some(WorkspaceOperand::Remote { .. }), Some(session)) | (None, Some(session)) => {
            workspaces::validate_named_session(session)?;
            workspaces::Switch {
                session: session.clone(),
                lock: None,
                folder: None,
                fresh: opts.fresh,
                recent_remote: None,
            }
        }
        (None, None) => workspaces::Switch {
            session: workspaces::last_session(),
            lock: None,
            folder: None,
            fresh: opts.fresh,
            recent_remote: None,
        },
    };
    if session_path(&next.session).is_none() {
        bail!(t!("invalid session name: {name}", name = next.session));
    }
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let instance = if instance::enabled() {
        match instance::Instance::claim(
            &next,
            opts.session.is_some(),
            initial_remote.as_ref(),
            #[cfg(any(target_os = "linux", windows))]
            owner.is_some(),
            #[cfg(target_os = "macos")]
            false,
        )? {
            Some(owner) => Some(owner),
            None => return Ok(()),
        }
    } else {
        None
    };
    let request = start_request(workspace.as_ref(), opts.session.as_deref());
    // The routed request above needs the command line's absolute spelling. Once this process owns
    // startup, enter and open the physical folder as before.
    if matches!(workspace, Some(WorkspaceOperand::Local(_))) {
        next.folder = next
            .folder
            .as_deref()
            .map(std::fs::canonicalize)
            .transpose()?;
    }
    // Canonical, as for `robotou .`, so a folder reached through a link has one session.
    let cwd = std::env::current_dir().and_then(std::fs::canonicalize).ok();
    // Only a bare, non-destructive named launch may join a live workspace. A
    // peer never reaches startup persistence, terminal restoration or plugins.
    #[cfg(target_os = "linux")]
    let request = if owner.is_none() && workspace.is_none() && opts.session.is_some() && !opts.fresh
    {
        workspaces::StartRequest::Join
    } else {
        request
    };
    let start = match workspaces::acquire_start(request, &next.session, cwd) {
        Ok(start) => start,
        #[cfg(target_os = "linux")]
        Err(err)
            if request == workspaces::StartRequest::Join && workspaces::is_session_busy(&err) =>
        {
            let stream =
                live::connect(&next.session).map_err(|_| workspaces::with_busy_hint(err))?;
            return live::run_peer(&next.session, stream);
        }
        Err(err) => return Err(err),
    };
    let mut last_session = workspaces::LastSessionMarker::new(&start);
    // Said once the first workspace is open.
    let start_notice = start.notice;
    if start.folder.is_some() {
        next.folder = start.folder;
    }
    next.session = start.session;
    next.lock = Some(start.lock);

    let _log = logging::init();
    // Connected while the first screen is made: a language server is started from the UI's thread,
    // which should not wait for the robotou server to start.
    if let Some(link) = local_link.clone() {
        std::thread::spawn(move || {
            if let Err(e) = link.client() {
                tracing::warn!("no robotou server on this machine: {e}");
            }
        });
    }
    // The vaults' passphrase is remembered in the system's credential store, unless
    // `[vault] remember = false`.
    if robotou_vault::remember_enabled(&persist::user_config_text()) {
        robotou_vault::Keyring::shared().set_store(std::sync::Arc::new(robotou_vault::SystemStore));
    }
    term_setup::install_panic_hook();
    update::clean_up();
    // Only the initial launch may change the process directory. Parked workspaces
    // continue running workers while Desk opens subsequent roots explicitly.
    if let Some(folder) = &next.folder {
        std::env::set_current_dir(folder)
            .with_context(|| format!("cannot enter {}", folder.display()))?;
    }
    #[cfg(any(target_os = "linux", windows))]
    let headless = owner.is_some();
    #[cfg(not(any(target_os = "linux", windows)))]
    let headless = false;
    #[cfg(feature = "desktop")]
    let graphical = !headless && desktop::wanted();
    #[cfg(not(feature = "desktop"))]
    let graphical = false;
    let mut display = (!headless && !graphical)
        .then(term_setup::enter)
        .transpose()?;
    // On Linux current_exe() can point at a deleted inode after replacement.
    let launch_path = std::env::current_exe().ok();
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if !headless {
        if let Some(path) = &launch_path {
            instance::remember_executable(path);
        }
    }
    let mut desk = desk::Desk::default();
    desk.can_restart = !headless && launch_path.is_some();
    desk.start_sync();
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        desk.instance = instance;
    }
    let mut app = if let Some((target, root)) = initial_remote {
        let mut app =
            persist::start_without_reopen(&next.session, next.fresh, local_link, next.lock);
        app.remote_open_at(&target, Some(root));
        app
    } else if matches!(workspace, Some(WorkspaceOperand::Local(_))) {
        persist::start_folder(
            &next.session,
            next.fresh,
            local_link,
            next.lock,
            next.folder.expect("a local operand has a folder"),
        )
    } else {
        persist::start(&next.session, next.fresh, local_link, next.lock)
    };
    if workspace.is_none()
        && opts.session.is_none()
        && !opts.fresh
        && !headless
        && start_notice.is_none()
    {
        desk.restore_open(&mut app);
    }
    if let Err(error) = desk.start_agent(&mut app) {
        app.alert(t!(
            "Could not open global chats. Using session history. {error}",
            error
        ));
    }
    if let Some(notice) = start_notice {
        app.notify(notice);
    }
    if let Err(error) = last_session.opened(&next.session) {
        app.notify(error.to_string());
    }
    workspaces::remember(workspaces::Place::Local(app.files_root()));
    let result = match display.as_mut() {
        #[cfg(feature = "desktop")]
        None if graphical => match desktop::run(&mut app, &mut desk) {
            Err(error)
                if std::env::var("ROBOTOU_DISPLAY").as_deref() != Ok("gui")
                    && std::io::stdin().is_terminal()
                    && std::io::stdout().is_terminal() =>
            {
                eprintln!("Desktop unavailable ({error:#}), using TUI");
                let (mut term, _guard) = term_setup::enter()?;
                run::run(&mut term, &mut app, &mut desk)
            }
            result => result,
        },
        Some((terminal, _)) => run::run(terminal, &mut app, &mut desk),
        #[cfg(any(target_os = "linux", windows))]
        None => owner.expect("headless owner").serve(&mut app, &mut desk),
        #[cfg(not(any(target_os = "linux", windows)))]
        None => unreachable!(),
    };
    let restart = desk.exit_action == Some(desk::ExitAction::Restart) && result.is_ok();
    let detached = !headless && app.detached;
    drop(app);
    drop(desk);
    // The screen is the shell's again before saying anything.
    drop(display);
    robotou_server::local::end();
    if restart {
        let mut command = std::process::Command::new(launch_path.context("missing executable")?);
        command.arg("--wait");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            return Err(command.exec().into());
        }
        #[cfg(not(unix))]
        {
            if graphical {
                command.spawn()?;
            } else {
                command.status()?;
            }
            return Ok(());
        }
    }
    if detached && result.is_ok() {
        println!(
            "{}",
            t!("robotou detached: its terminals keep running; run robotou to resume")
        );
    }
    result
}

fn local_folder_switch(folder: &std::path::Path, fresh: bool) -> Result<workspaces::Switch> {
    let requested = std::path::absolute(folder).map_err(|e| {
        anyhow::anyhow!(t!(
            "cannot open {folder}: {e}",
            folder = folder.display(),
            e
        ))
    })?;
    let physical = std::fs::canonicalize(&requested).map_err(|e| {
        anyhow::anyhow!(t!(
            "cannot open {folder}: {e}",
            folder = folder.display(),
            e
        ))
    })?;
    if !physical.is_dir() {
        bail!(t!("{folder} is not a folder", folder = physical.display()));
    }
    let session = workspaces::opening_folder_session(&requested, &physical)?.into_name();
    Ok(workspaces::Switch {
        session,
        lock: None,
        folder: Some(requested),
        fresh,
        recent_remote: None,
    })
}

#[cfg(test)]
mod main_tests {
    use super::*;

    #[test]
    fn only_a_start_without_folder_or_session_is_a_plain_start() {
        use workspaces::StartRequest::{Named, Plain, RemoteOperand};
        let local = WorkspaceOperand::Local(".".into());
        let remote = WorkspaceOperand::Remote {
            target: "dev".into(),
            root: "/srv".into(),
        };
        assert_eq!(start_request(None, None), Plain);
        assert_eq!(start_request(Some(&local), None), Named);
        assert_eq!(start_request(None, Some("work")), Named);
        assert_eq!(start_request(Some(&remote), None), RemoteOperand);
        assert_eq!(start_request(Some(&remote), Some("work")), Named);
    }

    #[cfg(unix)]
    #[test]
    fn initial_local_folder_keeps_the_requested_alias_for_session_resolution() {
        let data = tempfile::tempdir().unwrap();
        let _data = workspaces::test_data_dir(data.path());
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        let link = root.path().join("link");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let alias_session = workspaces::session_for_folder(&link);
        let mut saved = app::App::new_with_root(&link);
        let (_, lock) = workspaces::SessionLock::acquire_resolved(&alias_session).unwrap();
        saved.persist = true;
        saved.session_name = alias_session.clone();
        saved.session_lock = Some(lock);
        saved.save_now().unwrap();
        drop(saved);

        let next = local_folder_switch(&link, false).unwrap();
        assert_eq!(next.session, alias_session);
        assert_eq!(next.folder.as_deref(), Some(link.as_path()));
    }

    #[test]
    fn initial_local_folder_spelling_still_finds_its_saved_session() {
        let data = tempfile::tempdir().unwrap();
        let _data = workspaces::test_data_dir(data.path());
        let root = tempfile::tempdir().unwrap();
        let root = workspaces::strip_verbatim(std::fs::canonicalize(root.path()).unwrap());
        let folder = root.join("folder");
        std::fs::create_dir(&folder).unwrap();
        std::fs::create_dir(root.join("child")).unwrap();
        let name = workspaces::session_for_folder(&folder);
        let mut saved = app::App::new_with_root(&folder);
        let (_, lock) = workspaces::SessionLock::acquire_resolved(&name).unwrap();
        saved.persist = true;
        saved.session_name = name.clone();
        saved.session_lock = Some(lock);
        saved.save_now().unwrap();
        drop(saved);

        let with_parent = root.join("child").join("..").join("folder");
        let mut with_separator = folder.clone();
        with_separator.push("");
        assert!(with_separator
            .to_string_lossy()
            .ends_with(std::path::MAIN_SEPARATOR));
        for spelling in [with_parent, with_separator] {
            let next = local_folder_switch(&spelling, false).unwrap();
            assert_eq!(next.session, name, "{}", spelling.display());
        }
    }

    #[test]
    fn initial_local_folder_protects_unopenable_saved_files() {
        let data = tempfile::tempdir().unwrap();
        let _data = workspaces::test_data_dir(data.path());
        let root = tempfile::tempdir().unwrap();
        let root = workspaces::strip_verbatim(std::fs::canonicalize(root.path()).unwrap());

        for case in ["damaged", "rootless", "wrong-folder"] {
            let requested = root.join(case);
            let unrelated = root.join(format!("{case}-other"));
            std::fs::create_dir(&requested).unwrap();
            std::fs::create_dir(&unrelated).unwrap();
            let name = workspaces::session_for_folder(&requested);
            let path = robotou_core::session::session_path(&name).unwrap();
            let mut saved = app::App::new_with_root(if case == "wrong-folder" {
                &unrelated
            } else {
                &requested
            });
            let (_, lock) = workspaces::SessionLock::acquire_resolved(&name).unwrap();
            saved.persist = true;
            saved.session_name = name.clone();
            saved.session_lock = Some(lock);
            saved.save_now().unwrap();
            drop(saved);

            if case == "damaged" {
                std::fs::write(&path, b"not a session").unwrap();
            } else {
                let mut file: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                file.as_object_mut().unwrap().remove("session_id");
                if case == "rootless" {
                    let files = file["panes"]
                        .as_array_mut()
                        .unwrap()
                        .iter_mut()
                        .find(|pane| {
                            pane.get("kind")
                                == Some(&serde_json::json!(robotou_core::PaneKind::Files))
                        })
                        .unwrap();
                    files["state"].as_object_mut().unwrap().remove("root");
                }
                std::fs::write(&path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
            }
            let bytes = std::fs::read(&path).unwrap();
            let (_, lock) = workspaces::SessionLock::acquire_resolved(&name).unwrap();

            let app = persist::start_folder(&name, false, None, Some(lock), requested.clone());
            assert_eq!(app.files_root(), requested, "{case}");
            assert!(!app.persist, "{case}");
            assert!(
                app.status
                    .as_ref()
                    .is_some_and(|(notice, _)| notice.contains(if case == "damaged" {
                        "saved session was invalid; started fresh"
                    } else {
                        "not saved over it"
                    })),
                "{case}: {:?}",
                app.status
            );
            drop(app);
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{case}");
            if case != "damaged" {
                let file: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert!(file.get("session_id").is_none(), "{case}");
            }
        }
    }

    #[test]
    fn initial_local_folder_restores_a_healthy_saved_layout() {
        let data = tempfile::tempdir().unwrap();
        let _data = workspaces::test_data_dir(data.path());
        let root = tempfile::tempdir().unwrap();
        let root = workspaces::strip_verbatim(std::fs::canonicalize(root.path()).unwrap());
        let name = workspaces::session_for_folder(&root);
        let mut saved = app::App::new_with_root(&root);
        saved.ws.docks.left_width = 47;
        let (_, lock) = workspaces::SessionLock::acquire_resolved(&name).unwrap();
        saved.persist = true;
        saved.session_name = name.clone();
        saved.session_lock = Some(lock);
        saved.save_now().unwrap();
        drop(saved);
        let (_, lock) = workspaces::SessionLock::acquire_resolved(&name).unwrap();

        let app = persist::start_folder(&name, false, None, Some(lock), root.clone());
        assert_eq!(app.files_root(), root);
        assert_eq!(app.ws.docks.left_width, 47);
        assert!(app.persist);
    }

    #[test]
    fn version_line_has_name_and_version() {
        let line = version_line();
        assert!(line.starts_with("robotou "));
        assert!(line.contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn version_art_is_only_added_for_a_terminal() {
        assert_eq!(version_output(false, false, Some(80)), version_line());
        assert_eq!(version_output(true, true, Some(4)), version_line());
        assert!(version_output(true, false, None).contains("( o-o )"));
        let plain = version_output(true, false, Some(80));
        assert_eq!(plain.lines().next(), Some(version_line().as_str()));
        assert!(plain.contains("( o-o )") && !plain.contains("\x1b["));
        let coloured = version_output(true, true, Some(80));
        assert_eq!(coloured.lines().next(), Some(version_line().as_str()));
        assert!(coloured.contains("\x1b[92m") && coloured.contains("\x1b[33mo-o"));
    }

    #[test]
    fn workspace_title_uses_the_last_safe_path_component() {
        use workspaces::Place;
        let local = |path: &str| Place::Local(std::path::PathBuf::from(path));
        let remote = |root: &str| Place::Remote {
            target: "host".into(),
            root: root.into(),
        };
        assert_eq!(workspace_title(&local("/tmp/project")), "project");
        assert_eq!(workspace_title(&local("bad\nname")), "badname");
        assert_eq!(workspace_title(&remote("/srv/项目")), "项目");
        assert_eq!(workspace_title(&remote("/srv/my project/")), "my project");
        assert_eq!(workspace_title(&remote("C:\\work\\app")), "app");
        assert_eq!(workspace_title(&remote("/")), "/");
    }

    #[test]
    fn parses_flags() {
        let parsed = parse_args(["--session", "work", "--fresh"].map(String::from)).unwrap();
        assert_eq!(
            parsed,
            Parsed::Run(Options {
                session: Some("work".into()),
                workspace: None,
                fresh: true,
                wait: false
            })
        );
        assert!(parse_args(["--session".to_string()]).is_err());
        assert!(parse_args(["--bogus".to_string()]).is_err());
        let Ok(Parsed::Run(opts)) = parse_args(["~/src/app".to_string()]) else {
            panic!("a folder is an argument");
        };
        assert_eq!(opts.workspace.as_deref(), Some("~/src/app"));
        assert!(
            parse_args(["a", "b"].map(String::from)).is_err(),
            "one folder"
        );
        assert_eq!(parse_args(["--version".to_string()]), Ok(Parsed::Version));
        for flag in ["--outlook-sync", "--outlook-client", "--outlook-diagnose"] {
            assert!(parse_args([flag.to_string()]).is_ok());
            assert!(parse_args([flag, "argument"].map(String::from)).is_err());
        }
        for args in [
            ["--outlook-sync", "--fresh"],
            ["--outlook-sync", "path"],
            ["--fresh", "--outlook-sync"],
        ] {
            assert!(parse_args(args.map(String::from)).is_err());
        }
        assert!(matches!(
            parse_args(["--session", "work", "dev:/src"].map(String::from)),
            Ok(Parsed::Run(Options {
                session: Some(session),
                workspace: Some(workspace),
                wait: false,
        fresh: false,
            })) if session == "work" && workspace == "dev:/src"
        ));
    }

    #[test]
    fn grammar_validation_never_runs_the_delayed_workspace_classifier() {
        let probes = std::sync::atomic::AtomicUsize::new(0);
        let parsed = parse_grammar(["slow-mount/project", "--fresh"].map(String::from)).unwrap();
        assert!(matches!(parsed, Parsed::Run(_)));
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 0);

        let classified = workspace_operand_with("slow-mount/project", |_| {
            probes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(20));
            false
        });
        assert!(matches!(classified, WorkspaceOperand::Local(_)));
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn usage_lists_completions_after_update() {
        let update = USAGE.find("robotou update").unwrap();
        let completions = USAGE.find("robotou completions").unwrap();
        let server = USAGE.find("robotou server").unwrap();
        assert!(update < completions && completions < server);
        assert!(!USAGE.contains("__complete"));
    }

    #[test]
    fn collab_accepts_one_explicit_target_and_no_workspace_options() {
        let parse = |args: &str| parse_args(args.split_whitespace().map(str::to_owned));
        assert_eq!(
            parse("collab shared dev@box:/srv/app src/main.rs --device desk"),
            Ok(Parsed::Collab {
                name: "shared".into(),
                folder: "dev@box:/srv/app".into(),
                path: "src/main.rs".into(),
                device: Some("desk".into()),
            })
        );
        assert!(matches!(
            parse("collab shared . --resume --device laptop"),
            Ok(Parsed::Collab { path, device: Some(label), .. }) if path=="--resume" && label=="laptop"
        ));
        assert!(matches!(
            parse("collab shared . notes.txt"),
            Ok(Parsed::Collab { device: None, .. })
        ));
        for invalid in [
            "collab shared .",
            "collab shared . --resume file",
            "collab shared . file --resume",
            "collab shared . file --fresh",
            "collab shared . file --device",
            "collab shared . file --session another",
        ] {
            assert!(parse(invalid).is_err());
        }
    }

    #[test]
    fn parses_session_commands() {
        let args = |list: &[&str]| parse_args(list.iter().map(|s| s.to_string()));
        assert_eq!(
            args(&["session", "list", "--json"]),
            Ok(Parsed::Session(SessionCommand::List { json: true }))
        );
        assert_eq!(
            args(&["session", "rename", "old", "new"]),
            Ok(Parsed::Session(SessionCommand::Rename {
                old: "old".into(),
                new: "new".into()
            }))
        );
        assert_eq!(
            args(&["session", "delete", "work"]),
            Ok(Parsed::Session(SessionCommand::Delete {
                name: "work".into()
            }))
        );
        assert_eq!(
            args(&["session", "prune"]),
            Ok(Parsed::Session(SessionCommand::Prune {
                json: false,
                yes: false
            }))
        );
        assert!(args(&["session"]).is_err());
        assert!(args(&["session", "list", "extra"]).is_err());
        assert!(args(&["session", "rename", "only-one"]).is_err());
        assert!(args(&["session", "unknown"]).is_err());
    }

    #[test]
    fn parses_update() {
        let args = |list: &[&str]| parse_args(list.iter().map(|s| s.to_string()));
        assert_eq!(
            args(&["update"]),
            Ok(Parsed::Update {
                preview: false,
                check: false,
                force: false,
                from: None
            })
        );
        assert_eq!(
            args(&["update", "--check", "--force"]),
            Ok(Parsed::Update {
                preview: false,
                check: true,
                force: true,
                from: None
            })
        );
        assert!(args(&["update", "--now"]).is_err());
        assert_eq!(
            args(&[
                "update",
                "--from",
                "robotou-x86_64-unknown-linux-gnu.tar.gz"
            ]),
            Ok(Parsed::Update {
                preview: false,
                check: false,
                force: false,
                from: Some("robotou-x86_64-unknown-linux-gnu.tar.gz".into())
            })
        );
        assert!(args(&["update", "--from"]).is_err());
        assert_eq!(
            args(&["update", "--force", "--preview", "--check"]),
            Ok(Parsed::Update {
                preview: true,
                check: true,
                force: true,
                from: None
            })
        );
        for invalid in [
            &["update", "--preview", "--preview"][..],
            &["update", "--from", "archive", "--preview"],
            &["update", "--preview", "--from", "archive"],
            &["update", "--from", "--preview"],
        ] {
            assert!(args(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn parses_completion_commands_but_keeps_the_helper_out_of_usage() {
        assert_eq!(
            parse_args(["completions", "bash"].map(String::from)),
            Ok(Parsed::Completions(vec!["bash".into()]))
        );
        assert_eq!(
            parse_args(["__complete", "0", "--", ""].map(String::from)),
            Ok(Parsed::Complete(vec!["0".into(), "--".into(), "".into()]))
        );
        assert!(!USAGE.contains("__complete"));
    }
}

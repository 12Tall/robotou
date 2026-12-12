//! robotou: a terminal workspace for coding, agents and SQL.

mod agent;
mod agent_remote;
mod agent_tools;
mod app;
mod changes;
mod cmdbar;
mod completions;
mod confirm;
mod context_menu;
mod debug;
#[allow(dead_code, unused_imports)]
mod file_web;
mod find_files;
mod hintbar;
mod host_metrics;
mod jobs;
mod logging;
mod lsp;
mod mail_agent;
mod mail_web;
mod mentions;
mod menubar;
mod modes;
mod mouse;
mod palette;
mod palette_view;
mod panes;
mod persist;
mod plugin_requests;
mod plugins;
mod ports;
mod preview;
mod project;
mod publication_gate;
mod remember;
mod remote;
mod remote_dirs;
mod remote_file_ops;
mod remote_files;
mod remote_server;
mod replace_files;
mod run;
mod ssh_password;
mod statusbar;
mod term_sessions;
mod term_setup;
mod tooltip;
mod transfer;
mod transfer_confirm;
mod ui;
mod update;
mod update_box;
#[allow(dead_code)]
mod web_local;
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
mod plugin_tests;
#[cfg(test)]
mod remote_tests;
#[cfg(test)]
mod sql_tests;
#[cfg(test)]
mod tests;

use anyhow::{bail, Context as _, Result};
use robotou_core::session::session_path;
use robotou_core::t;

const USAGE: &str = "usage: robotou [<folder>] [--session <name>] [--fresh] [--version]
       robotou update [--check] [--force] [--from <archive>]
       robotou completions bash|zsh|fish|powershell|install [shell]
       robotou server run|attach|list|kill|stop|status

  <folder>          open this folder, with its own session (default: the last workspace)
  --session <name>  session to load and save
  --fresh           ignore the saved session and start a new workspace
  --version         print the version and exit
  update            install the newest build (the nightly release) over this one
    --check         only say whether there is a newer one
    --force         install it even over a local build, or the same build
    --from <archive>  install a release archive copied here (no internet); checked
                    against the SHA256SUMS beside it when there is one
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

#[derive(Debug, PartialEq, Eq)]
struct Options {
    /// The session named with `--session`.
    session: Option<String>,
    /// The folder to open.
    folder: Option<String>,
    fresh: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Run(Options),
    Update {
        check: bool,
        force: bool,
        /// A release archive copied here, installed without internet.
        from: Option<std::path::PathBuf>,
    },
    Completions(Vec<String>),
    Complete(Vec<String>),
    Print(String),
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Parsed, String> {
    let mut opts = Options {
        session: None,
        folder: None,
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
    if iter.peek().is_some_and(|a| a == "update") {
        iter.next();
        let (mut check, mut force, mut from) = (false, false, None);
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--check" => check = true,
                "--force" => force = true,
                "--from" => match iter.next() {
                    Some(path) => from = Some(std::path::PathBuf::from(path)),
                    None => return Err(format!("{}\n{USAGE}", t!("--from needs an archive"))),
                },
                "-h" | "--help" => return Ok(Parsed::Print(USAGE.to_string())),
                other => {
                    return Err(format!(
                        "{}\n{USAGE}",
                        t!("unknown argument: {other}", other)
                    ))
                }
            }
        }
        return Ok(Parsed::Update { check, force, from });
    }
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--version" | "-V" => return Ok(Parsed::Print(version_line())),
            "-h" | "--help" => return Ok(Parsed::Print(USAGE.to_string())),
            "--fresh" => opts.fresh = true,
            "--session" => {
                opts.session = Some(iter.next().ok_or_else(|| t!("--session needs a name"))?);
            }
            other if !other.starts_with('-') && opts.folder.is_none() => {
                opts.folder = Some(other.to_string());
            }
            other => {
                return Err(format!(
                    "{}\n{USAGE}",
                    t!("unknown argument: {other}", other)
                ))
            }
        }
    }
    Ok(Parsed::Run(opts))
}

fn main() -> Result<()> {
    // Started by `ssh` to ask for a host's password (see `robotou_remote::askpass`).
    if let Some(code) = robotou_remote::askpass::help() {
        std::process::exit(code);
    }
    // Messages of the command line are in robotou's language too.
    persist::set_language(&persist::user_config_text());
    // `robotou server …`: the server that keeps terminals running (see `robotou_server`).
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "server") {
        std::process::exit(robotou_server::cli::main(&args[1..]));
    }
    let opts = match parse_args(args) {
        Ok(Parsed::Run(opts)) => opts,
        Ok(Parsed::Print(text)) => {
            println!("{text}");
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
            from: None,
        }) => {
            return update::run(check, force, &mut |line| println!("{line}"));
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
    // The workspace to start with: the folder given, the session named, or the last one.
    let mut next = match (&opts.folder, &opts.session) {
        (Some(_), Some(_)) => bail!(t!("give a folder or --session, not both")),
        (Some(folder), None) => {
            let folder = std::fs::canonicalize(workspaces::expand(folder))
                .map_err(|e| anyhow::anyhow!(t!("cannot open {folder}: {e}", folder, e)))?;
            if !folder.is_dir() {
                bail!(t!("{folder} is not a folder", folder = folder.display()));
            }
            workspaces::Switch {
                session: workspaces::session_for_folder(&folder),
                folder: Some(folder),
                select: None,
            }
        }
        (None, Some(session)) => workspaces::Switch {
            session: session.clone(),
            folder: None,
            select: None,
        },
        (None, None) => workspaces::Switch {
            session: workspaces::last_session(),
            folder: None,
            select: None,
        },
    };
    if session_path(&next.session).is_none() {
        bail!(t!("invalid session name: {name}", name = next.session));
    }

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
    if remember::enabled(&persist::user_config_text()) {
        robotou_otp::Keyring::shared().set_store(std::sync::Arc::new(remember::SystemStore));
    }
    term_setup::install_panic_hook();
    update::clean_up();
    let mut fresh = opts.fresh;
    let (mut terminal, guard) = term_setup::enter()?;
    let mut detached = false;
    // Each workspace runs until it quits, or switches to another (`workspace open`, the picker).
    let result = loop {
        if let Some(folder) = &next.folder {
            if let Err(e) = std::env::set_current_dir(folder) {
                tracing::warn!("cannot enter {}: {e}", folder.display());
            }
        }
        let mut app = persist::start(&next.session, fresh, local_link.clone());
        if let Some(path) = next.select.take() {
            app.broadcast(&robotou_core::PaneEvent::FilesChanged(Some(path)));
        }
        fresh = false;
        workspaces::set_last_session(&next.session);
        workspaces::remember(workspaces::Place::Local(app.files_root()));
        if let Err(err) = run::run(&mut terminal, &mut app) {
            break Err(err);
        }
        match app.switch_to.take() {
            Some(to) => next = to,
            None => {
                detached = app.detached;
                break Ok(());
            }
        }
        // Nothing of the workspace left behind stays on screen, images included.
        drop(app);
        if let Err(err) = terminal.clear() {
            break Err(err.into());
        }
    };
    // The screen is the shell's again before saying anything.
    drop(guard);
    robotou_server::local::end();
    if detached && result.is_ok() {
        println!(
            "{}",
            t!("robotou detached: its terminals keep running; run robotou to resume")
        );
    }
    result
}

#[cfg(test)]
mod main_tests {
    use super::*;

    #[test]
    fn version_line_has_name_and_version() {
        let line = version_line();
        assert!(line.starts_with("robotou "));
        assert!(line.contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn parses_flags() {
        let parsed = parse_args(["--session", "work", "--fresh"].map(String::from)).unwrap();
        assert_eq!(
            parsed,
            Parsed::Run(Options {
                session: Some("work".into()),
                folder: None,
                fresh: true
            })
        );
        assert!(parse_args(["--session".to_string()]).is_err());
        assert!(parse_args(["--bogus".to_string()]).is_err());
        let Ok(Parsed::Run(opts)) = parse_args(["~/src/app".to_string()]) else {
            panic!("a folder is an argument");
        };
        assert_eq!(opts.folder.as_deref(), Some("~/src/app"));
        assert!(
            parse_args(["a", "b"].map(String::from)).is_err(),
            "one folder"
        );
        assert!(matches!(
            parse_args(["--version".to_string()]),
            Ok(Parsed::Print(_))
        ));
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
    fn parses_update() {
        let args = |list: &[&str]| parse_args(list.iter().map(|s| s.to_string()));
        assert_eq!(
            args(&["update"]),
            Ok(Parsed::Update {
                check: false,
                force: false,
                from: None
            })
        );
        assert_eq!(
            args(&["update", "--check", "--force"]),
            Ok(Parsed::Update {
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
                check: false,
                force: false,
                from: Some("robotou-x86_64-unknown-linux-gnu.tar.gz".into())
            })
        );
        assert!(args(&["update", "--from"]).is_err());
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

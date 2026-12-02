//! robotou: a terminal workspace for coding, agents, SQL and office work.

mod agent;
mod agent_remote;
mod agent_tools;
mod app;
mod cmdbar;
mod context_menu;
mod debug;
mod hintbar;
mod logging;
mod lsp;
mod mentions;
mod modes;
mod mouse;
mod panes;
mod persist;
mod remote;
mod remote_files;
mod run;
mod term_setup;
mod ui;
mod update;

#[cfg(test)]
mod agent_tests;
#[cfg(test)]
mod debug_tests;
#[cfg(test)]
mod lsp_tests;
#[cfg(test)]
mod remote_tests;
#[cfg(test)]
mod sql_tests;
#[cfg(test)]
mod tests;

use anyhow::{bail, Result};
use robotou_core::session::session_path;

const USAGE: &str = "usage: robotou [--session <name>] [--fresh] [--version]
       robotou update [--check] [--force]

  --session <name>  session to load and save (default: default)
  --fresh           ignore the saved session and start a new workspace
  --version         print the version and exit
  update            install the newest build (the nightly release) over this one
    --check         only say whether there is a newer one
    --force         install it even over a local build, or the same build";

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
    session: String,
    fresh: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Run(Options),
    Update { check: bool, force: bool },
    Print(String),
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Parsed, String> {
    let mut opts = Options {
        session: "default".to_string(),
        fresh: false,
    };
    let mut iter = args.into_iter().peekable();
    if iter.peek().is_some_and(|a| a == "update") {
        iter.next();
        let (mut check, mut force) = (false, false);
        for arg in iter {
            match arg.as_str() {
                "--check" => check = true,
                "--force" => force = true,
                "-h" | "--help" => return Ok(Parsed::Print(USAGE.to_string())),
                other => return Err(format!("unknown argument: {other}\n{USAGE}")),
            }
        }
        return Ok(Parsed::Update { check, force });
    }
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--version" | "-V" => return Ok(Parsed::Print(version_line())),
            "-h" | "--help" => return Ok(Parsed::Print(USAGE.to_string())),
            "--fresh" => opts.fresh = true,
            "--session" => {
                opts.session = iter
                    .next()
                    .ok_or_else(|| "--session needs a name".to_string())?;
            }
            other => return Err(format!("unknown argument: {other}\n{USAGE}")),
        }
    }
    Ok(Parsed::Run(opts))
}

fn main() -> Result<()> {
    // Run as the browser's Chromium watchdog: see `robotou_browser::chromium`.
    let mut raw = std::env::args_os().skip(1);
    if raw
        .next()
        .is_some_and(|a| a == robotou_browser::chromium::WATCHDOG_ARG)
    {
        robotou_browser::chromium::watchdog_main(raw.collect());
    }
    robotou_browser::chromium::use_watchdog();
    let opts = match parse_args(std::env::args().skip(1)) {
        Ok(Parsed::Run(opts)) => opts,
        Ok(Parsed::Print(text)) => {
            println!("{text}");
            return Ok(());
        }
        Ok(Parsed::Update { check, force }) => {
            return update::run(check, force, &mut |line| println!("{line}"));
        }
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    if session_path(&opts.session).is_none() {
        bail!("invalid session name: {}", opts.session);
    }

    let _log = logging::init();
    term_setup::install_panic_hook();
    update::clean_up();
    let mut app = persist::start(&opts.session, opts.fresh);
    let (mut terminal, _guard) = term_setup::enter()?;
    let result = run::run(&mut terminal, &mut app);
    // Chromium, if the browser started it, does not outlive robotou.
    robotou_browser::chromium::shutdown();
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
                session: "work".into(),
                fresh: true
            })
        );
        assert!(parse_args(["--session".to_string()]).is_err());
        assert!(parse_args(["--bogus".to_string()]).is_err());
        assert!(matches!(
            parse_args(["--version".to_string()]),
            Ok(Parsed::Print(_))
        ));
    }

    #[test]
    fn parses_update() {
        let args = |list: &[&str]| parse_args(list.iter().map(|s| s.to_string()));
        assert_eq!(
            args(&["update"]),
            Ok(Parsed::Update {
                check: false,
                force: false
            })
        );
        assert_eq!(
            args(&["update", "--check", "--force"]),
            Ok(Parsed::Update {
                check: true,
                force: true
            })
        );
        assert!(args(&["update", "--now"]).is_err());
    }
}

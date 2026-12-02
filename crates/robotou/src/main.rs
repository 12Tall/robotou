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

  --session <name>  session to load and save (default: default)
  --fresh           ignore the saved session and start a new workspace
  --version         print the version and exit";

/// Text shown by `robotou --version`.
fn version_line() -> String {
    format!("robotou {}", env!("CARGO_PKG_VERSION"))
}

#[derive(Debug, PartialEq, Eq)]
struct Options {
    session: String,
    fresh: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Run(Options),
    Print(String),
}

fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<Parsed, String> {
    let mut opts = Options {
        session: "default".to_string(),
        fresh: false,
    };
    let mut iter = args.into_iter();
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
        assert!(line.ends_with(env!("CARGO_PKG_VERSION")));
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
}

//! Windows SSH hosts (M7.6-5): OpenSSH for Windows runs a remote command with `cmd.exe /c`, so
//! the lines robotou sends there are `cmd` lines. Each starts with a plain word (`echo`, `call`,
//! `cd`), never a quote, so `cmd /c` keeps every quote as written. Paths have two forms: SFTP
//! uses `/C:/Users/me`, and commands `C:\Users\me`. A host whose OpenSSH default shell is
//! PowerShell is not supported yet.

use crate::probe::Capabilities;

/// Where robotou installs the server ([`crate::deploy::INSTALL_DIR`] under the user's
/// profile), as a `cmd` line names it: `%USERPROFILE%\.robotou\bin\robotou.exe`.
pub fn server_path() -> String {
    format!(
        r"%USERPROFILE%\{}\robotou.exe",
        crate::deploy::INSTALL_DIR.replace('/', "\\")
    )
}

/// The probe for a Windows host: the same `key=value` report as the POSIX one, between the
/// same markers, on one line (`cmd /c` stops at a newline). The server counts when it answers
/// `server status` with 0 or 3; `cmd /c exit 9` first, so a missing server reads as neither.
/// Each `if` is in parentheses, so the `&` after it always runs what follows.
pub fn probe_command() -> String {
    let server = server_path();
    [
        "echo robotou-probe-begin".to_string(),
        "echo os=Windows".to_string(),
        "echo arch=%PROCESSOR_ARCHITECTURE%".to_string(),
        "echo hostname=%COMPUTERNAME%".to_string(),
        "echo home=%USERPROFILE%".to_string(),
        "echo shell=%ComSpec%".to_string(),
        "cmd /c exit 9".to_string(),
        format!("(if exist \"{server}\" call \"{server}\" server status <nul >nul 2>&1)"),
        format!(
            "(if errorlevel 3 (if not errorlevel 4 echo server={server}) \
             else (if not errorlevel 1 echo server={server}))"
        ),
        format!("(if exist \"{server}\" call \"{server}\" --version <nul 2>nul)"),
        "echo robotou-probe-end".to_string(),
    ]
    .join("& ")
}

/// Puts a Windows report in the form the rest of robotou uses: `x86_64`/`aarch64` for the
/// architecture, and the home folder as SFTP sees it (`/C:/Users/me`).
pub fn normalize(caps: &mut Capabilities) {
    caps.arch = match caps.arch.to_ascii_uppercase().as_str() {
        "AMD64" | "X64" => "x86_64".into(),
        "ARM64" => "aarch64".into(),
        "X86" => "x86".into(),
        _ => caps.arch.clone(),
    };
    caps.home = sftp_path(&caps.home);
}

/// `C:\Users\me` as SFTP names it: `/C:/Users/me`. A path in that form already is kept.
pub fn sftp_path(native: &str) -> String {
    if native.starts_with('/') {
        return native.to_string();
    }
    format!("/{}", native.replace('\\', "/").trim_end_matches('/'))
}

/// `/C:/Users/me` as a command takes it: `C:\Users\me`.
pub fn native_path(sftp: &str) -> String {
    let path = sftp.strip_prefix('/').unwrap_or(sftp).replace('/', "\\");
    // `C:` alone is the current folder of drive C; `C:\` is its root.
    if path.len() == 2 && path.ends_with(':') {
        format!("{path}\\")
    } else {
        path
    }
}

/// `arg` for a `cmd` line: as it is when plain, else in double quotes. `"` cannot be in a
/// Windows path or in a name robotou makes; it is dropped.
pub fn cmd_quote(arg: &str) -> String {
    let arg = arg.replace('"', "");
    let plain = !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:\\/=,+@".contains(&b));
    if plain {
        arg
    } else {
        format!("\"{arg}\"")
    }
}

/// A `cmd` line that runs `program` with `args`, starting with `call` so no quote comes first.
pub fn cmd_call(program: &str, args: &[&str]) -> String {
    let mut line = format!("call {}", cmd_quote(program));
    for arg in args {
        line.push(' ');
        line.push_str(&cmd_quote(arg));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_go_between_sftp_and_windows_forms() {
        assert_eq!(sftp_path(r"C:\Users\me"), "/C:/Users/me");
        assert_eq!(sftp_path(r"C:\Users\me\"), "/C:/Users/me");
        assert_eq!(sftp_path("/C:/Users/me"), "/C:/Users/me");
        assert_eq!(native_path("/C:/Users/me/p q"), r"C:\Users\me\p q");
        assert_eq!(native_path("/C:"), r"C:\");
    }

    #[test]
    fn a_report_takes_the_usual_names() {
        let mut caps = Capabilities {
            os: "Windows".into(),
            arch: "AMD64".into(),
            home: r"C:\Users\runneradmin".into(),
            ..Capabilities::default()
        };
        normalize(&mut caps);
        assert_eq!(caps.arch, "x86_64");
        assert_eq!(caps.home, "/C:/Users/runneradmin");
        assert!(caps.is_windows());
    }

    #[test]
    fn cmd_lines_quote_what_needs_it_and_start_with_a_word() {
        assert_eq!(cmd_quote("robotou-dev-p-1"), "robotou-dev-p-1");
        assert_eq!(cmd_quote(r"C:\a b\c"), r#""C:\a b\c""#);
        assert_eq!(cmd_quote(""), r#""""#);
        assert_eq!(
            cmd_call(r"C:\Users\a b\robotou.exe", &["server", "kill", "s 1"]),
            r#"call "C:\Users\a b\robotou.exe" server kill "s 1""#
        );
        assert_eq!(server_path(), r"%USERPROFILE%\.robotou\bin\robotou.exe");
        let probe = probe_command();
        assert!(probe.starts_with("echo robotou-probe-begin& "), "{probe}");
        assert!(probe.ends_with("echo robotou-probe-end"), "{probe}");
    }
}

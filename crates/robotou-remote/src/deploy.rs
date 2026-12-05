//! Puts robotou's terminal server on a host (M7.6-4), once the user asked for it: the binary goes
//! over SFTP to a temporary name in `~/.robotou/bin`, its SHA-256 is checked on the host, it must
//! answer `server status` there, and only then is it renamed into place. Nothing runs as root and
//! nothing outside `~/.robotou` is touched. Where the binary comes from (a release download,
//! checked against the release's own digest) is the caller's business.

use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use robotou_core::t;

use crate::probe::Capabilities;
use crate::quote::sh_command;
use crate::sftp::{Sftp, SftpError};
use crate::ssh::Transport;

/// Where on a host, under its `$HOME`, the server is installed; the probe looks there first.
pub const INSTALL_DIR: &str = ".robotou/bin";

/// How long one remote check may take.
const RUN_TIMEOUT: Duration = Duration::from_secs(60);

/// The release target whose binary runs on a host with these capabilities (`uname -s`,
/// `uname -m`); `None` where no build is published.
pub fn target_for(caps: &Capabilities) -> Option<&'static str> {
    match (caps.os.as_str(), caps.arch.as_str()) {
        // Static builds, so the host's libc does not matter.
        ("Linux", "x86_64" | "amd64") => Some("x86_64-unknown-linux-musl"),
        ("Linux", "aarch64" | "arm64") => Some("aarch64-unknown-linux-musl"),
        ("Darwin", "arm64" | "aarch64") => Some("aarch64-apple-darwin"),
        _ => None,
    }
}

/// The installed server's path on a host whose `$HOME` is `home`.
pub fn install_path(home: &str) -> String {
    format!("{}/{INSTALL_DIR}/robotou", home.trim_end_matches('/'))
}

/// Uploads `binary` (whose SHA-256 is `sha256`, hex) to `destination` and installs it as
/// [`install_path`]. `open` starts the SFTP session; `transport` runs the checks. Returns the
/// installed path. On any failure the temporary file is removed and an installed server, if any,
/// is left as it was.
pub fn install(
    transport: &dyn Transport,
    open: impl FnOnce() -> Result<Sftp, SftpError>,
    destination: &str,
    home: &str,
    binary: &[u8],
    sha256: &str,
    cancel: &AtomicBool,
) -> Result<String, String> {
    if !home.starts_with('/') {
        return Err(t!("the host did not say where its home folder is"));
    }
    let home = home.trim_end_matches('/');
    let dot = format!("{home}/.robotou");
    let dir = format!("{home}/{INSTALL_DIR}");
    let path = install_path(home);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let temp = format!("{dir}/.robotou.upload-{nanos}");

    let mut sftp = open().map_err(|e| t!("cannot open SFTP: {e}", e))?;
    let client = sftp.client();
    for (folder, mode) in [(&dot, 0o700), (&dir, 0o755)] {
        if client.stat(folder).is_err() {
            client
                .mkdir(folder, mode)
                .map_err(|e| t!("cannot create {folder} on the host: {e}", folder, e))?;
        }
    }
    client
        .write_file(&temp, binary, 0o755, true)
        .map_err(|e| t!("cannot upload to {temp}: {e}", temp, e))?;
    let checked = client
        .set_permissions(&temp, 0o755)
        .map_err(|e| t!("cannot make {temp} executable: {e}", temp, e))
        .and_then(|()| check_digest(transport, destination, &temp, sha256, cancel))
        .and_then(|()| check_runs(transport, destination, &temp, cancel));
    if let Err(why) = checked {
        let _ = client.remove(&temp);
        return Err(why);
    }
    if !client.rename_replaces() {
        // Plain SFTP v3 does not rename over a file; this server's rename is not atomic then.
        let _ = client.remove(&path);
    }
    if let Err(e) = client.rename(&temp, &path) {
        let _ = client.remove(&temp);
        return Err(t!("cannot move the upload to {path}: {e}", path, e));
    }
    Ok(path)
}

/// The SHA-256 the host computes for `path` must be `expected`.
fn check_digest(
    transport: &dyn Transport,
    destination: &str,
    path: &str,
    expected: &str,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let script = r#"if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi"#;
    let out = transport
        .run(
            destination,
            &sh_command(&["sh", "-c", script, "sh", path]),
            RUN_TIMEOUT,
            cancel,
        )
        .map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let got = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .find(|word| word.len() == 64 && word.chars().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase);
    match got {
        Some(got) if got == expected.to_ascii_lowercase() => Ok(()),
        Some(got) => Err(t!(
            "the upload does not match its SHA-256 on the host (got {got}, expected {expected})",
            got,
            expected
        )),
        None => Err(t!(
            "the host cannot compute a SHA-256 (no sha256sum or shasum): {stderr}",
            stderr = out.stderr.trim()
        )),
    }
}

/// `path server status` must answer as a robotou with the server does: 0 (running) or 3 (not).
fn check_runs(
    transport: &dyn Transport,
    destination: &str,
    path: &str,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let out = transport
        .run(
            destination,
            &sh_command(&[
                "sh",
                "-c",
                r#""$1" server status </dev/null >/dev/null"#,
                "sh",
                path,
            ]),
            RUN_TIMEOUT,
            cancel,
        )
        .map_err(|e| e.to_string())?;
    match out.status {
        Some(0 | 3) => Ok(()),
        _ => Err(t!(
            "the uploaded robotou does not run on the host ({stderr}); nothing was installed",
            stderr = match out.stderr.trim() {
                "" => format!("exit {:?}", out.status),
                text => text.to_string(),
            }
        )),
    }
}

/// The line that removes the server from a host: the installed robotou stops its server and
/// deletes itself and its files (`robotou server uninstall`).
pub fn uninstall_command() -> String {
    let script = format!(
        r#"p="$HOME/{INSTALL_DIR}/robotou"; if [ -x "$p" ]; then exec "$p" server uninstall; else echo "no robotou server in $p" >&2; exit 4; fi"#
    );
    sh_command(&["sh", "-c", &script])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(os: &str, arch: &str) -> Capabilities {
        Capabilities {
            os: os.into(),
            arch: arch.into(),
            ..Capabilities::default()
        }
    }

    #[test]
    fn hosts_get_the_build_of_their_platform_or_none() {
        assert_eq!(
            target_for(&caps("Linux", "x86_64")),
            Some("x86_64-unknown-linux-musl")
        );
        assert_eq!(
            target_for(&caps("Linux", "aarch64")),
            Some("aarch64-unknown-linux-musl")
        );
        assert_eq!(
            target_for(&caps("Darwin", "arm64")),
            Some("aarch64-apple-darwin")
        );
        assert_eq!(target_for(&caps("Linux", "armv7l")), None);
        assert_eq!(target_for(&caps("FreeBSD", "amd64")), None);
        assert_eq!(target_for(&caps("Darwin", "x86_64")), None);
    }

    #[test]
    fn the_server_goes_under_the_home_folder() {
        assert_eq!(install_path("/home/a/"), "/home/a/.robotou/bin/robotou");
        assert_eq!(install_path("/home/a"), "/home/a/.robotou/bin/robotou");
    }
}

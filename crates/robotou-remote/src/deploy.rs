//! Puts robotou's terminal server on a host (M7.6-4), once the user asked for it: the binary goes
//! via a verified host download or SFTP to a temporary name in `~/.robotou/bin`, its SHA-256 is checked on the host, it must
//! answer `server status` there, and only then is it renamed into place. Nothing runs as root and
//! nothing outside `~/.robotou` is touched. Where the binary comes from (a release download,
//! checked against the release's own digest) is the caller's business.

mod delta;
mod download;
pub use delta::serve as serve_delta;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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
        ("Windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

/// The installed server's path on a host whose `$HOME` is `home`, as SFTP names it
/// (`/C:/Users/me/.robotou/bin/robotou.exe` on Windows).
pub fn install_path(home: &str, windows: bool) -> String {
    let exe = if windows { ".exe" } else { "" };
    format!("{}/{INSTALL_DIR}/robotou{exe}", home.trim_end_matches('/'))
}

/// The installed server's path as the host's probe reports it: on Windows, `C:\…`.
pub fn reported_path(home: &str, windows: bool) -> String {
    let path = install_path(home, windows);
    if windows {
        crate::windows::native_path(&path)
    } else {
        path
    }
}

/// Uploads `binary` (whose SHA-256 is `sha256`, hex) to `destination` and installs it as
/// [`install_path`]. `open` starts the SFTP session; `transport` runs the checks. Returns the
/// installed path, as the probe reports it. On any failure the temporary file is removed and an
/// installed server, if any, is left as it was. A Windows host (`windows`) gets `robotou.exe`
/// and `cmd` lines (see [`crate::windows`]).
#[allow(clippy::too_many_arguments)]
pub fn install(
    transport: &dyn Transport,
    open: impl FnOnce() -> Result<Sftp, SftpError>,
    destination: &str,
    home: &str,
    windows: bool,
    binary: &[u8],
    sha256: &str,
    cancel: &AtomicBool,
) -> Result<String, String> {
    install_with(
        transport,
        open,
        destination,
        home,
        windows,
        binary,
        sha256,
        cancel,
        &mut |_, _| {},
    )
}

/// [`install`], telling `uploaded` the bytes sent so far and the size while it uploads.
#[allow(clippy::too_many_arguments)]
pub fn install_with(
    transport: &dyn Transport,
    open: impl FnOnce() -> Result<Sftp, SftpError>,
    destination: &str,
    home: &str,
    windows: bool,
    binary: &[u8],
    sha256: &str,
    cancel: &AtomicBool,
    uploaded: &mut dyn FnMut(u64, u64),
) -> Result<String, String> {
    install_package(
        transport,
        open,
        destination,
        home,
        windows,
        Package::Upload {
            binary,
            sha256,
            uploaded,
        },
        cancel,
    )?
    .ok_or_else(|| t!("stopped"))
}

/// Try the client's pinned release on the host. None requests an SFTP fallback.
/// Cancellation or a failed final rename must never start another transfer.
#[allow(clippy::too_many_arguments)]
pub fn install_direct(
    transport: &dyn Transport,
    open: impl FnOnce() -> Result<Sftp, SftpError>,
    destination: &str,
    home: &str,
    windows: bool,
    url: &str,
    sha256: &str,
    cancel: &AtomicBool,
) -> Result<Option<String>, String> {
    install_package(
        transport,
        open,
        destination,
        home,
        windows,
        Package::Download { url, sha256 },
        cancel,
    )
}

enum Package<'a> {
    Upload {
        binary: &'a [u8],
        sha256: &'a str,
        uploaded: &'a mut dyn FnMut(u64, u64),
    },
    Download {
        url: &'a str,
        sha256: &'a str,
    },
}

fn install_package(
    transport: &dyn Transport,
    open: impl FnOnce() -> Result<Sftp, SftpError>,
    destination: &str,
    home: &str,
    windows: bool,
    package: Package<'_>,
    cancel: &AtomicBool,
) -> Result<Option<String>, String> {
    let check_cancel = || {
        if cancel.load(Ordering::Relaxed) {
            Err(t!("stopped"))
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    if !home.starts_with('/') {
        return Err(t!("the host did not say where its home folder is"));
    }
    let home = home.trim_end_matches('/');
    let dot = format!("{home}/.robotou");
    let dir = format!("{home}/{INSTALL_DIR}");
    let path = install_path(home, windows);
    let mut nonce = [0; 16];
    getrandom::getrandom(&mut nonce).map_err(|e| e.to_string())?;
    let nonce = u128::from_le_bytes(nonce).to_string();
    // Windows runs only what ends in `.exe`.
    let temp = format!(
        "{dir}/.robotou.upload-{nonce}{}",
        if windows { ".exe" } else { "" }
    );
    let host = Host {
        transport,
        destination,
        windows,
        cancel,
    };

    let mut sftp = open().map_err(|e| t!("cannot open SFTP: {e}", e))?;
    let client = sftp.client();
    for (folder, mode) in [(&dot, 0o700), (&dir, 0o755)] {
        if client.stat(folder).is_err() {
            client
                .mkdir(folder, mode)
                .map_err(|e| t!("cannot create {folder} on the host: {e}", folder, e))?;
        }
    }
    let direct = matches!(&package, Package::Download { .. });
    let prepared = match package {
        Package::Download { url, sha256 } => {
            let archive = format!("{dir}/.robotou.archive-{nonce}");
            let result = host.download(&archive, &temp, url, sha256);
            let _ = sftp.client().remove(&archive);
            result
        }
        Package::Upload {
            binary,
            sha256,
            uploaded,
        } => {
            (|| {
                // This role is served by the installed executable, independently of any live daemon.
                // An old build that does not know delta-v1 simply gets a normal upload.
                check_cancel()?;
                let candidate = if (delta::MIN..=delta::LIMIT).contains(&binary.len())
                    && sftp.client().lstat(&path).is_ok_and(|a| {
                        a.is_file() && a.size.is_some_and(|s| s <= delta::LIMIT as u64)
                    }) {
                    host.delta(&path, None)
                        .and_then(|index| delta::plan(&index, binary, cancel))
                } else {
                    None
                };
                check_cancel()?;
                let mut send = |sftp: &mut Sftp, name: &str, data: &[u8]| {
                    let size = data.len() as u64;
                    uploaded(0, size);
                    check_cancel()?;
                    sftp.client()
                        .write_file_with(name, data, 0o600, true, &mut |done| {
                            uploaded(done, size);
                            !cancel.load(Ordering::Relaxed)
                        })
                        .map_err(|e| t!("cannot upload to {temp}: {e}", temp = name, e))
                };
                let mut staged = false;
                if let Some(patch) = candidate {
                    let patch_name = format!("{dir}/.robotou.delta-{nonce}");
                    send(&mut sftp, &patch_name, &patch)?;
                    let client = sftp.client();
                    let applied = !cancel.load(Ordering::Relaxed)
                        && host.delta(&path, Some(&nonce)).is_some();
                    let _ = client.remove(&patch_name);
                    if applied
                        && !cancel.load(Ordering::Relaxed)
                        && host.check_digest(&temp, sha256).is_ok()
                    {
                        staged = true;
                    } else {
                        let _ = client.remove(&temp);
                    }
                }
                if !staged {
                    check_cancel()?;
                    send(&mut sftp, &temp, binary)?;
                    check_cancel()?;
                    host.check_digest(&temp, sha256)?;
                }
                Ok(())
            })()
        }
    };
    let client = sftp.client();
    let checked = prepared
        .and_then(|()| check_cancel())
        .and_then(|()| {
            client
                .set_permissions(&temp, 0o755)
                .map_err(|e| t!("cannot make {temp} executable: {e}", temp, e))
        })
        .and_then(|()| host.check_runs(&temp))
        .and_then(|()| check_cancel());
    if let Err(why) = checked {
        let _ = client.remove(&temp);
        check_cancel()?;
        return if direct { Ok(None) } else { Err(why) };
    }
    let mut aside = None;
    if windows {
        // Windows neither overwrites nor deletes an `.exe` that runs (the server being
        // upgraded, or a kept job's keeper), but renames it: the old one is moved aside, and
        // removed by a later install once nothing runs it.
        for entry in client.read_dir(&dir).unwrap_or_default() {
            if entry.name.starts_with(robotou_server::cli::REPLACED_PREFIX) {
                let _ = client.remove(&format!("{dir}/{}", entry.name));
            }
        }
    }
    if (windows || !client.rename_replaces()) && client.lstat(&path).is_ok() {
        let old = format!(
            "{dir}/{}{nonce}{}",
            robotou_server::cli::REPLACED_PREFIX,
            if windows { ".exe" } else { "" }
        );
        if let Err(e) = client.rename(&path, &old) {
            let _ = client.remove(&temp);
            return Err(t!("cannot move the old {path} aside: {e}", path, e));
        }
        aside = Some(old);
    }
    if let Err(e) = client.rename(&temp, &path) {
        let _ = client.remove(&temp);
        if let Some(old) = aside {
            // The installed server stays as it was.
            let _ = client.rename(&old, &path);
        }
        return Err(t!("cannot move the upload to {path}: {e}", path, e));
    }
    if let Some(old) = aside {
        // A Windows process can still hold this file. A later upgrade retries cleanup.
        let _ = client.remove(&old);
    }
    Ok(Some(reported_path(home, windows)))
}

/// The host the checks run on.
struct Host<'a> {
    transport: &'a dyn Transport,
    destination: &'a str,
    windows: bool,
    cancel: &'a AtomicBool,
}

impl Host<'_> {
    fn run(&self, line: &str) -> Result<crate::ssh::RunOutput, String> {
        self.transport
            .run(self.destination, line, RUN_TIMEOUT, self.cancel)
            .map_err(|e| e.to_string())
    }

    fn delta(&self, path: &str, nonce: Option<&str>) -> Option<Vec<u8>> {
        let mut args = vec!["server", "delta-v1"];
        if let Some(nonce) = nonce {
            args.push(nonce);
        }
        let command = if self.windows {
            crate::windows::cmd_call(&crate::windows::native_path(path), &args)
        } else {
            args.insert(0, path);
            sh_command(&args)
        };
        let out = self.run(&command).ok()?;
        (out.status == Some(0)).then_some(out.stdout)
    }

    /// The SHA-256 the host computes for `path` (SFTP form) must be `expected`.
    fn check_digest(&self, path: &str, expected: &str) -> Result<(), String> {
        let line = if self.windows {
            let native = crate::windows::native_path(path);
            crate::windows::cmd_call("certutil", &["-hashfile", &native, "SHA256"])
        } else {
            let script = r#"if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi"#;
            sh_command(&["sh", "-c", script, "sh", path])
        };
        let out = self.run(&line)?;
        match digest_in(&String::from_utf8_lossy(&out.stdout)) {
            Some(got) if out.status==Some(0) && got == expected.to_ascii_lowercase() => Ok(()),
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

    /// `path server status` must answer as a robotou with the server does: 0 (running) or 3.
    fn check_runs(&self, path: &str) -> Result<(), String> {
        let line = if self.windows {
            let native = crate::windows::native_path(path);
            format!(
                "{} <nul >nul",
                crate::windows::cmd_call(&native, &["server", "status"])
            )
        } else {
            sh_command(&[
                "sh",
                "-c",
                r#""$1" server status </dev/null >/dev/null"#,
                "sh",
                path,
            ])
        };
        let out = self.run(&line)?;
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
}

/// The hex SHA-256 in what `sha256sum`, `shasum` or `certutil` printed (`certutil` may space
/// its bytes apart).
fn digest_in(text: &str) -> Option<String> {
    let is_digest = |w: &str| w.len() == 64 && w.chars().all(|c| c.is_ascii_hexdigit());
    text.lines().find_map(|line| {
        let first = line.split_whitespace().next()?;
        if is_digest(first) {
            return Some(first.to_ascii_lowercase());
        }
        let joined: String = line.split_whitespace().collect();
        is_digest(&joined).then(|| joined.to_ascii_lowercase())
    })
}

/// The line that removes the server from a host: the installed robotou stops its server and
/// deletes itself and its files (`robotou server uninstall`). On Windows (`windows`, with the
/// home folder `home` as SFTP names it) a running program cannot delete its own file, and `del`
/// says nothing when it cannot either: the line deletes it after the server has ended, trying
/// for up to about 30 s while the stopped server lets go of it, and fails when it stays.
pub fn uninstall_command(home: &str, windows: bool) -> String {
    if windows {
        let exe = reported_path(home, true);
        let bin = exe.trim_end_matches(r"\robotou.exe");
        let dot = bin.trim_end_matches(r"\bin");
        // The only `%` is the loop's, so `cmd` expands nothing else in the line.
        return format!(
            r#"if exist "{exe}" (call "{exe}" server uninstall && ((for /l %i in (1,1,30) do @(if exist "{exe}" (del /f "{exe}" 2>nul & if exist "{exe}" ping -n 2 127.0.0.1 >nul))) & (if exist "{exe}" (echo cannot remove {exe} 1>&2& exit /b 1) else (echo removed {exe}& rmdir "{bin}" 2>nul & rmdir "{dot}" 2>nul & exit /b 0)))) else (echo no robotou server in {exe} 1>&2& exit /b 4)"#
        );
    }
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
            None,
            "macOS is not supported"
        );
        assert_eq!(target_for(&caps("Linux", "armv7l")), None);
        assert_eq!(target_for(&caps("FreeBSD", "amd64")), None);
        assert_eq!(target_for(&caps("Darwin", "x86_64")), None);
        assert_eq!(
            target_for(&caps("Windows", "x86_64")),
            Some("x86_64-pc-windows-msvc")
        );
        assert_eq!(target_for(&caps("Windows", "aarch64")), None);
    }

    #[test]
    fn the_server_goes_under_the_home_folder() {
        assert_eq!(
            install_path("/home/a/", false),
            "/home/a/.robotou/bin/robotou"
        );
        assert_eq!(
            install_path("/home/a", false),
            "/home/a/.robotou/bin/robotou"
        );
        assert_eq!(
            install_path("/C:/Users/a", true),
            "/C:/Users/a/.robotou/bin/robotou.exe"
        );
        assert_eq!(
            reported_path("/C:/Users/a", true),
            r"C:\Users\a\.robotou\bin\robotou.exe"
        );
    }

    /// On Windows the server cannot delete its running file: the line does after it ends.
    #[test]
    fn the_windows_uninstall_line_deletes_the_program_after_it_ends() {
        let line = uninstall_command("/C:/Users/a", true);
        let exe = r"C:\Users\a\.robotou\bin\robotou.exe";
        assert!(
            line.starts_with(&format!(
                r#"if exist "{exe}" (call "{exe}" server uninstall && ((for /l %i in (1,1,30) do @(if exist "#
            )),
            "{line}"
        );
        assert!(
            line.contains(
                r#"rmdir "C:\Users\a\.robotou\bin" 2>nul & rmdir "C:\Users\a\.robotou" 2>nul"#
            ),
            "{line}"
        );
        assert_eq!(line.matches('%').count(), 1, "only the loop's: {line}");
        assert!(uninstall_command("/home/a", false).starts_with("sh -c "));
    }

    #[test]
    fn digests_are_read_from_each_tool() {
        let digest = "ab".repeat(32);
        assert_eq!(
            digest_in(&format!("{digest}  /tmp/x\n")),
            Some(digest.clone())
        );
        let spaced: String = digest
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            digest_in(&format!(
                "SHA256 hash of C:\\x.exe:\r\n{}\r\nCertUtil: -hashfile command completed successfully.\r\n",
                spaced.to_uppercase()
            )),
            Some(digest)
        );
        assert_eq!(digest_in("nothing here"), None);
    }
}

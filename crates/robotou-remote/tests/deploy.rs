//! Installing the server on a host (M7.6-4) over OpenSSH's real `sftp-server` (run over pipes),
//! with the host's commands run by the local `sh`: the upload lands in `~/.robotou/bin` only when
//! its digest matches and it answers `server status`. Ignored by default; CI runs them in the "SSH
//! servers" job, and `server_ssh` does it against a real SSH server:
//!
//! ```sh
//! ROBOTOU_TEST_SFTP_SERVER=/usr/lib/openssh/sftp-server \
//!   cargo test -p robotou-remote --test deploy -- --ignored
//! ```

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use robotou_remote::deploy::{install, install_path};
use robotou_remote::{RunOutput, Sftp, SshError, Transport};

/// Runs the "remote" command line with the local `sh`, as a host's login shell would.
struct LocalShell;

impl Transport for LocalShell {
    fn run(
        &self,
        _destination: &str,
        remote_command: &str,
        _timeout: Duration,
        _cancel: &AtomicBool,
    ) -> Result<RunOutput, SshError> {
        let out = Command::new("sh")
            .args(["-c", remote_command])
            .output()
            .unwrap();
        Ok(RunOutput {
            status: out.status.code(),
            stdout: out.stdout,
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

fn open() -> Result<Sftp, robotou_remote::SftpError> {
    let program = std::env::var_os("ROBOTOU_TEST_SFTP_SERVER")
        .expect("set ROBOTOU_TEST_SFTP_SERVER to an sftp-server binary");
    Sftp::spawn(Command::new(program))
}

/// A stand-in robotou: answers `server status` as one with no server running does.
const GOOD: &[u8] = b"#!/bin/sh\n[ \"$1 $2\" = \"server status\" ] && exit 3\nexit 1\n";
/// A binary that does not run on this host.
const BROKEN: &[u8] = b"#!/bin/sh\necho 'cannot execute: required file not found' >&2\nexit 127\n";

fn sha256(data: &[u8]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("f");
    std::fs::write(&file, data).unwrap();
    let out = Command::new("sha256sum").arg(&file).output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

fn deploy(home: &Path, binary: &[u8], digest: &str) -> Result<String, String> {
    install(
        &LocalShell,
        open,
        "host",
        home.to_str().unwrap(),
        false,
        binary,
        digest,
        &AtomicBool::new(false),
    )
}

/// What `~/.robotou/bin` holds.
fn bin(home: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(home.join(".robotou/bin"))
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn a_checked_upload_is_installed_under_the_home_folder() {
    let home = tempfile::tempdir().unwrap();
    let path = deploy(home.path(), GOOD, &sha256(GOOD)).unwrap();
    assert_eq!(path, install_path(home.path().to_str().unwrap(), false));
    assert_eq!(std::fs::read(&path).unwrap(), GOOD);
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(Path::new(&path)), 0o755);
    assert_eq!(mode(&home.path().join(".robotou")), 0o700);
    assert_eq!(bin(home.path()), ["robotou"], "no upload left behind");

    // Again, over the installed one.
    let newer = [GOOD, b"# newer\n"].concat();
    deploy(home.path(), &newer, &sha256(&newer)).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), newer);
    assert_eq!(bin(home.path()), ["robotou"]);
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn a_wrong_digest_or_a_binary_that_does_not_run_installs_nothing() {
    let home = tempfile::tempdir().unwrap();
    let wrong = deploy(home.path(), GOOD, &"0".repeat(64)).unwrap_err();
    assert!(wrong.contains("SHA-256"), "{wrong}");
    assert_eq!(bin(home.path()), Vec::<String>::new());

    let broken = deploy(home.path(), BROKEN, &sha256(BROKEN)).unwrap_err();
    assert!(broken.contains("does not run"), "{broken}");
    assert!(broken.contains("required file not found"), "{broken}");
    assert_eq!(bin(home.path()), Vec::<String>::new());

    // An installed server stays when a later upload fails.
    deploy(home.path(), GOOD, &sha256(GOOD)).unwrap();
    deploy(home.path(), BROKEN, &sha256(BROKEN)).unwrap_err();
    assert_eq!(
        std::fs::read(home.path().join(".robotou/bin/robotou")).unwrap(),
        GOOD
    );
    assert_eq!(bin(home.path()), ["robotou"]);
}

/// Run the real download and extraction commands against an offline fixture.
struct HostDownload<'a>(&'a Path);
impl Transport for HostDownload<'_> {
    fn run(
        &self,
        dest: &str,
        cmd: &str,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<RunOutput, SshError> {
        let env = format!("PATH={}:$PATH; ", self.0.display());
        LocalShell.run(dest, &(env + cmd), timeout, cancel)
    }
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn direct_download_checks_the_archive_and_preserves_the_installed_copy_on_failure() {
    use robotou_remote::deploy::install_direct;
    let work = tempfile::tempdir().unwrap();
    let make = |name: &str, bytes: &[u8]| {
        let path = work.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    make(
        "curl",
        br#"#!/bin/sh
while [ "$1" != "-o" ]; do shift || exit 1; done
cp "$(dirname "$0")/archive" "$2"
"#,
    );
    let folder = "robotou-x86_64-unknown-linux-musl";
    std::fs::create_dir(work.path().join(folder)).unwrap();
    let home = work.path().join("user's home");
    std::fs::create_dir(&home).unwrap();
    let url =
        format!("https://github.com/12Tall/robotou/releases/download/v0.10.3/{folder}.tar.gz");
    let direct = |hash: &str, stop: bool| {
        install_direct(
            &HostDownload(work.path()),
            open,
            "host",
            home.to_str().unwrap(),
            false,
            &url,
            hash,
            &AtomicBool::new(stop),
        )
    };
    let pack = |bytes: &[u8]| {
        make(&format!("{folder}/robotou"), bytes);
        assert!(Command::new("tar")
            .current_dir(work.path())
            .args(["-czf", "archive", folder])
            .status()
            .unwrap()
            .success());
        sha256(&std::fs::read(work.path().join("archive")).unwrap())
    };
    let verified = pack(GOOD);
    let installed = direct(&verified, false).unwrap().unwrap();
    assert_eq!(std::fs::read(&installed).unwrap(), GOOD);
    let next = [GOOD, b"# version two\n"].concat();
    let newer = pack(&next);
    assert!(direct(&verified, false).unwrap().is_none());
    assert!(direct(&newer, true).is_err());
    assert_eq!(std::fs::read(&installed).unwrap(), GOOD);
    assert!(direct(&newer, false).unwrap().is_some());
    assert!(direct(&pack(BROKEN), false).unwrap().is_none());
    make("curl", b"#!/bin/sh\nexit 28\n");
    assert!(direct(&verified, false).unwrap().is_none());
    assert_eq!(std::fs::read(&installed).unwrap(), next);
    assert_eq!(bin(&home), ["robotou"]);
    deploy(&home, GOOD, &sha256(GOOD)).unwrap();
    assert_eq!(std::fs::read(&installed).unwrap(), GOOD);
}

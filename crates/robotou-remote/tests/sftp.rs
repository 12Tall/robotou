//! The SFTP client against OpenSSH's real `sftp-server`, run directly over pipes (no network, no
//! login). Ignored by default; CI runs them in the "SSH servers" job:
//!
//! ```sh
//! ROBOTOU_TEST_SFTP_SERVER=/usr/lib/openssh/sftp-server \
//!   cargo test -p robotou-remote --test sftp -- --ignored
//! ```
//!
//! Without `ROBOTOU_TEST_SFTP_SERVER` they fail rather than pass without running.

use std::fs;
use std::process::Command;

use robotou_remote::sftp::status;
use robotou_remote::{Sftp, SftpError};

fn server() -> Sftp {
    let program = std::env::var_os("ROBOTOU_TEST_SFTP_SERVER")
        .expect("set ROBOTOU_TEST_SFTP_SERVER to an sftp-server binary");
    Sftp::spawn(Command::new(program)).expect("sftp handshake")
}

fn dir() -> (tempfile::TempDir, String) {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().to_str().unwrap().to_string();
    (tmp, path)
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn writes_reads_and_stats_a_file() {
    let (_tmp, root) = dir();
    let mut sftp = server();
    let c = sftp.client();
    let path = format!("{root}/hello.txt");
    c.write_file(&path, b"hello\n", 0o640, false).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"hello\n");
    assert_eq!(c.read_file(&path, 1024).unwrap(), b"hello\n");
    let attrs = c.stat(&path).unwrap();
    assert_eq!(attrs.size, Some(6));
    assert!(attrs.is_file());
    assert_eq!(attrs.permissions.unwrap() & 0o777, 0o640);
    assert!(attrs.mtime.is_some());
    // Writing again replaces the contents.
    c.write_file(&path, b"bye", 0o644, false).unwrap();
    assert_eq!(c.read_file(&path, 1024).unwrap(), b"bye");
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn a_large_binary_file_round_trips() {
    let (_tmp, root) = dir();
    let mut sftp = server();
    let c = sftp.client();
    let data: Vec<u8> = (0..1_000_003u32).map(|i| (i * 7 % 251) as u8).collect();
    let path = format!("{root}/blob.bin");
    c.write_file(&path, &data, 0o644, false).unwrap();
    assert_eq!(fs::read(&path).unwrap(), data);
    assert_eq!(c.read_file(&path, 2_000_000).unwrap(), data);
    assert_eq!(
        c.read_file(&path, 999_999),
        Err(SftpError::TooLarge(999_999))
    );
    // The session is still usable after the refused read.
    assert_eq!(c.stat(&path).unwrap().size, Some(data.len() as u64));
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn lists_a_directory_with_types() {
    let (_tmp, root) = dir();
    fs::create_dir(format!("{root}/src")).unwrap();
    fs::write(format!("{root}/README.md"), "x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("README.md", format!("{root}/link")).unwrap();
    let mut sftp = server();
    let mut entries = sftp.client().read_dir(&root).unwrap();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["README.md", "link", "src"]);
    assert!(entries[0].attrs.is_file());
    assert!(entries[1].attrs.is_symlink(), "a symlink is not followed");
    assert!(entries[2].attrs.is_dir());
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn rename_replaces_and_exclusive_create_refuses() {
    let (_tmp, root) = dir();
    let mut sftp = server();
    let c = sftp.client();
    assert!(c.rename_replaces(), "OpenSSH offers posix-rename");
    let (a, b) = (format!("{root}/a"), format!("{root}/b"));
    c.write_file(&a, b"new", 0o644, false).unwrap();
    c.write_file(&b, b"old", 0o644, false).unwrap();
    c.rename(&a, &b).unwrap();
    assert_eq!(fs::read(&b).unwrap(), b"new");
    assert!(!fs::exists(&a).unwrap());

    let err = c.write_file(&b, b"clobber", 0o644, true).unwrap_err();
    assert!(matches!(err, SftpError::Status { .. }), "{err:?}");
    assert_eq!(
        fs::read(&b).unwrap(),
        b"new",
        "an exclusive create leaves the file alone"
    );
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn mkdir_remove_rmdir_and_realpath() {
    let (_tmp, root) = dir();
    let mut sftp = server();
    let c = sftp.client();
    let sub = format!("{root}/sub");
    c.mkdir(&sub, 0o755).unwrap();
    c.write_file(&format!("{sub}/f"), b"", 0o644, false)
        .unwrap();
    assert_eq!(
        c.realpath(&format!("{sub}/../sub/f")).unwrap(),
        format!("{}/sub/f", fs::canonicalize(&root).unwrap().display())
    );
    let err = c.rmdir(&sub).unwrap_err();
    assert!(
        matches!(err, SftpError::Status { .. }),
        "not empty: {err:?}"
    );
    c.remove(&format!("{sub}/f")).unwrap();
    c.rmdir(&sub).unwrap();
    assert!(!fs::exists(&sub).unwrap());
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn missing_paths_are_not_found_and_keep_the_session() {
    let (_tmp, root) = dir();
    let mut sftp = server();
    let c = sftp.client();
    let missing = format!("{root}/nope");
    for err in [
        c.stat(&missing).unwrap_err(),
        c.read_file(&missing, 10).unwrap_err(),
        c.read_dir(&missing).unwrap_err(),
        c.remove(&missing).unwrap_err(),
    ] {
        assert!(err.is_not_found(), "{err:?}");
        assert!(!err.is_fatal());
    }
    let err = c.read_dir(&format!("{root}/nope/deeper")).unwrap_err();
    assert!(matches!(err, SftpError::Status { code, .. } if code == status::NO_SUCH_FILE));
    assert!(c.realpath(".").unwrap().starts_with('/'));
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn a_program_that_is_not_an_sftp_server_fails_the_handshake() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "echo not sftp >&2; exit 3"]);
    let Err(err) = Sftp::spawn(cmd) else {
        panic!("handshake succeeded");
    };
    assert!(err.to_string().contains("not sftp"), "{err}");
}

//! `RemoteBackend` over OpenSSH's real `sftp-server` (run over pipes) lists a tree exactly as
//! `LocalBackend` does. Ignored by default; CI runs them in the "SSH servers" job:
//!
//! ```sh
//! ROBOTOU_TEST_SFTP_SERVER=/usr/lib/openssh/sftp-server \
//!   cargo test -p robotou-remote --test remote_backend -- --ignored
//! ```

use std::fs;
use std::path::Path;
use std::process::Command;

use robotou_core::workspace_fs::{FileSystemBackend, LocalBackend, RelPath};
use robotou_remote::{Base, RemoteBackend, RemoteFiles, Sftp, StoreError};

fn sftp_server() -> std::ffi::OsString {
    std::env::var_os("ROBOTOU_TEST_SFTP_SERVER")
        .expect("set ROBOTOU_TEST_SFTP_SERVER to an sftp-server binary")
}

fn remote(root: &Path) -> RemoteBackend {
    let program = sftp_server();
    RemoteBackend::new(root.to_str().unwrap(), move || {
        Sftp::spawn(Command::new(&program))
    })
    .unwrap()
}

/// A project with nested ignore rules, a re-include, `.git`, dotfiles and a symlink.
fn project() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    for dir in [
        ".git/objects",
        ".github",
        "src/bin",
        "target/debug",
        "web/dist",
        "web/src",
        "logs",
    ] {
        fs::create_dir_all(r.join(dir)).unwrap();
    }
    for (file, text) in [
        (".gitignore", "target/\n*.log\n"),
        (".git/HEAD", "ref"),
        (".github/ci.yml", ""),
        (".env", ""),
        ("README.md", ""),
        ("src/main.rs", ""),
        ("src/bin/tool.rs", ""),
        ("target/debug/app", ""),
        ("web/.gitignore", "dist\n!keep.log\n"),
        ("web/dist/app.js", ""),
        ("web/src/index.ts", ""),
        ("web/keep.log", ""),
        ("web/drop.log", ""),
        ("logs/today.log", ""),
    ] {
        fs::write(r.join(file), text).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink("src", r.join("src-link")).unwrap();
    tmp
}

fn sorted_dir(b: &dyn FileSystemBackend, dir: &str) -> Vec<(String, bool)> {
    let dir = if dir.is_empty() {
        RelPath::root()
    } else {
        RelPath::parse(dir).unwrap()
    };
    let mut out: Vec<(String, bool)> = b
        .list_dir(&dir)
        .unwrap()
        .into_iter()
        .map(|e| (e.name, e.is_dir))
        .collect();
    out.sort();
    out
}

fn sorted_files(b: &dyn FileSystemBackend, cap: usize) -> Vec<String> {
    let mut out: Vec<String> = b
        .list_files(cap)
        .unwrap()
        .into_iter()
        .map(|p| p.as_str().to_string())
        .collect();
    out.sort();
    out
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn lists_directories_like_the_local_backend() {
    let tmp = project();
    let local = LocalBackend::new(tmp.path());
    let remote = remote(tmp.path());
    // A deep directory first, before its parents were listed: their rules still apply.
    for dir in ["web/src", "", "src", "web", "logs", ".github"] {
        assert_eq!(
            sorted_dir(&remote, dir),
            sorted_dir(&local, dir),
            "listing {dir:?}"
        );
    }
    let root = sorted_dir(&remote, "");
    assert!(
        root.contains(&("src-link".into(), false)),
        "a symlink is not a directory"
    );
    assert!(!root.iter().any(|(n, _)| n == ".git" || n == "target"));
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn lists_files_like_the_local_backend() {
    let tmp = project();
    let local = LocalBackend::new(tmp.path());
    let remote = remote(tmp.path());
    let files = sorted_files(&remote, 20_000);
    assert_eq!(files, sorted_files(&local, 20_000));
    assert_eq!(
        files,
        [
            ".env",
            ".github/ci.yml",
            ".gitignore",
            "README.md",
            "src/bin/tool.rs",
            "src/main.rs",
            "web/.gitignore",
            "web/keep.log",
            "web/src/index.ts"
        ]
    );
    // The cap bounds the walk.
    assert!(remote.list_files(3).unwrap().len() < files.len());
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn a_missing_directory_is_not_found() {
    let tmp = project();
    let err = remote(tmp.path())
        .list_dir(&RelPath::parse("nope").unwrap())
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
}

#[cfg(unix)]
#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn a_broken_session_is_replaced_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let tmp = project();
    let program = sftp_server();
    let opened = Arc::new(AtomicUsize::new(0));
    let count = opened.clone();
    // Each session's server is ended after 1 s, as a dropped connection would end it.
    let backend = RemoteBackend::new(tmp.path().to_str().unwrap(), move || {
        count.fetch_add(1, Ordering::SeqCst);
        let mut cmd = Command::new("timeout");
        cmd.arg("1").arg(&program);
        Sftp::spawn(cmd)
    })
    .unwrap();
    let first = sorted_dir(&backend, "src");
    assert_eq!(opened.load(Ordering::SeqCst), 1);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert_eq!(sorted_dir(&backend, "src"), first);
    assert_eq!(opened.load(Ordering::SeqCst), 2, "one new session, no more");
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn fetch_reads_a_file_with_its_version_and_refuses_others() {
    let tmp = project();
    fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    let remote = remote(tmp.path());
    let got = remote
        .fetch(&RelPath::parse("src/main.rs").unwrap(), 1024)
        .unwrap();
    assert_eq!(got.data, b"fn main() {}\n");
    assert_eq!(got.version.size, 13);
    assert!(got.version.mtime.is_some());
    let err = remote
        .fetch(&RelPath::parse("src").unwrap(), 1024)
        .unwrap_err();
    assert!(err.to_string().contains("not a regular file"), "{err}");
    let err = remote
        .fetch(&RelPath::parse("src/main.rs").unwrap(), 4)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::FileTooLarge);
    let err = remote
        .fetch(&RelPath::parse("nope").unwrap(), 4)
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

fn rel(path: &str) -> RelPath {
    RelPath::parse(path).unwrap()
}

/// Files in `dir` whose names look like a save's temporary copy.
fn leftovers(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".robotou-") && n.ends_with(".tmp"))
        .collect()
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn store_replaces_the_file_it_was_fetched_from_and_keeps_its_mode() {
    let tmp = project();
    let file = tmp.path().join("src/main.rs");
    fs::write(&file, "old\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
    }
    let remote = remote(tmp.path());
    let fetched = remote.fetch(&rel("src/main.rs"), 1024).unwrap();
    let saved = remote
        .store(
            &rel("src/main.rs"),
            b"new\n",
            Base::Version(fetched.version),
        )
        .unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"new\n");
    assert_eq!(saved.size, 4);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }
    // The new version is the base of the next save.
    remote
        .store(&rel("src/main.rs"), b"newer\n", Base::Version(saved))
        .unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"newer\n");
    assert!(leftovers(&tmp.path().join("src")).is_empty());
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn store_refuses_when_the_host_changed_and_leaves_it_alone() {
    let tmp = project();
    let file = tmp.path().join("README.md");
    fs::write(&file, "one\n").unwrap();
    let remote = remote(tmp.path());
    let fetched = remote.fetch(&rel("README.md"), 1024).unwrap();

    // Same size, written within the same second: only the contents tell.
    fs::write(&file, "two\n").unwrap();
    let err = remote
        .store(&rel("README.md"), b"mine\n", Base::Version(fetched.version))
        .unwrap_err();
    assert!(matches!(err, StoreError::Conflict(_)), "{err}");
    assert_eq!(
        fs::read(&file).unwrap(),
        b"two\n",
        "the host's change is kept"
    );

    // Deleted on the host.
    fs::remove_file(&file).unwrap();
    let err = remote
        .store(&rel("README.md"), b"mine\n", Base::Version(fetched.version))
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Conflict(ref why) if why.contains("deleted")),
        "{err}"
    );
    assert!(!file.exists());

    // A save that already reached the host (its answer lost) succeeds when tried again.
    fs::write(&file, "mine\n").unwrap();
    remote
        .store(&rel("README.md"), b"mine\n", Base::Version(fetched.version))
        .unwrap();
    fs::remove_file(&file).unwrap();

    // Overwriting on purpose works.
    remote
        .store(&rel("README.md"), b"mine\n", Base::Any)
        .unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"mine\n");
    assert!(leftovers(tmp.path()).is_empty());
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn store_creates_a_new_file_but_never_over_an_existing_one() {
    let tmp = project();
    let remote = remote(tmp.path());
    remote
        .store(&rel("src/new.rs"), b"fresh\n", Base::New)
        .unwrap();
    assert_eq!(fs::read(tmp.path().join("src/new.rs")).unwrap(), b"fresh\n");
    let err = remote
        .store(&rel("src/new.rs"), b"again\n", Base::New)
        .unwrap_err();
    assert!(matches!(err, StoreError::Conflict(_)), "{err}");
    assert_eq!(fs::read(tmp.path().join("src/new.rs")).unwrap(), b"fresh\n");
}

#[cfg(unix)]
#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn store_refuses_a_symlink_and_a_missing_directory() {
    let tmp = project();
    fs::write(tmp.path().join("target.txt"), "t\n").unwrap();
    std::os::unix::fs::symlink("target.txt", tmp.path().join("link.txt")).unwrap();
    let remote = remote(tmp.path());
    let err = remote.store(&rel("link.txt"), b"x", Base::Any).unwrap_err();
    assert!(
        matches!(err, StoreError::Failed(ref e) if e.to_string().contains("symbolic link")),
        "{err}"
    );
    assert_eq!(fs::read(tmp.path().join("target.txt")).unwrap(), b"t\n");
    assert!(tmp.path().join("link.txt").is_symlink());

    let err = remote
        .store(&rel("no/such/dir.txt"), b"x", Base::New)
        .unwrap_err();
    assert!(matches!(err, StoreError::Failed(_)), "{err}");
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn uploads_and_downloads_copy_files_without_overwriting_by_accident() {
    let tmp = project();
    let remote = remote(tmp.path());
    let file = rel("src/upload.bin");
    let data: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    remote.write_file(&file, &data, false).unwrap();
    assert_eq!(fs::read(tmp.path().join("src/upload.bin")).unwrap(), data);
    assert_eq!(remote.read_file(&file, 1 << 20).unwrap(), data);
    assert!(remote.read_file(&file, 1000).is_err(), "over the limit");
    let err = remote.write_file(&file, b"other", false).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists, "{err}");
    assert_eq!(fs::read(tmp.path().join("src/upload.bin")).unwrap(), data);
    remote.write_file(&file, b"other", true).unwrap();
    assert_eq!(
        fs::read(tmp.path().join("src/upload.bin")).unwrap(),
        b"other"
    );
    assert!(remote.read_file(&rel("src"), 1024).is_err(), "a folder");
    assert!(leftovers(&tmp.path().join("src")).is_empty());
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SFTP_SERVER"]
fn makes_folders_and_moves_entries_like_the_local_backend_never_over_one() {
    for which in ["local", "remote"] {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        fs::create_dir(r.join("src")).unwrap();
        fs::write(r.join("a.txt"), "a").unwrap();
        fs::write(r.join("src/b.txt"), "b").unwrap();
        let backend: Box<dyn FileSystemBackend> = if which == "local" {
            Box::new(LocalBackend::new(r))
        } else {
            Box::new(remote(r))
        };
        let rel = |p: &str| RelPath::parse(p).unwrap();
        backend.create_dir(&rel("docs")).unwrap();
        assert!(r.join("docs").is_dir(), "{which}");
        let again = backend.create_dir(&rel("docs")).unwrap_err();
        assert_eq!(again.kind(), std::io::ErrorKind::AlreadyExists, "{which}");

        backend.rename(&rel("a.txt"), &rel("docs/a.txt")).unwrap();
        assert_eq!(
            fs::read_to_string(r.join("docs/a.txt")).unwrap(),
            "a",
            "{which}"
        );
        backend.rename(&rel("src"), &rel("docs/src")).unwrap();
        assert!(
            r.join("docs/src/b.txt").is_file(),
            "{which}: a folder moves whole"
        );
        // Never over another entry.
        fs::write(r.join("c.txt"), "c").unwrap();
        let over = backend
            .rename(&rel("c.txt"), &rel("docs/a.txt"))
            .unwrap_err();
        assert_eq!(over.kind(), std::io::ErrorKind::AlreadyExists, "{which}");
        assert_eq!(
            fs::read_to_string(r.join("docs/a.txt")).unwrap(),
            "a",
            "{which}"
        );
        assert!(r.join("c.txt").is_file(), "{which}");
    }
}

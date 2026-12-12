//! A Windows SSH host (M7.6-5): the probe, files over SFTP, the terminal server installed, a
//! shell kept across a dropped connection, files through the server (M8-3), ended, and the
//! server removed, all through OpenSSH for Windows and `cmd`. Ignored by default; CI's "SSH server (Windows)" job installs OpenSSH
//! Server on the runner and runs it against `localhost`:
//!
//! ```powershell
//! $env:ROBOTOU_TEST_WINDOWS_SSH_CONFIG = "$dir\ssh_config"   # with a `Host win` entry
//! cargo test -p robotou --test windows_ssh -- --ignored
//! ```
//!
//! The lines run here are the ones robotou sends (see `remote.rs`'s `host_attach_line` and its
//! unit tests); they are built with the same helpers.

#![cfg(windows)]

mod ssh_login;

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, PtySize};
use robotou_remote::windows::{cmd_call, cmd_quote, native_path};
use robotou_remote::{Capabilities, OpenSsh, RunOutput, Sftp, SshOptions, Transport};
use sha2::Digest;

const TIMEOUT: Duration = Duration::from_secs(60);
const HOST: &str = "win";

fn config() -> PathBuf {
    std::env::var_os("ROBOTOU_TEST_WINDOWS_SSH_CONFIG")
        .expect("set ROBOTOU_TEST_WINDOWS_SSH_CONFIG to an ssh_config with a `Host win` entry")
        .into()
}

fn transport() -> OpenSsh {
    OpenSsh::new(SshOptions {
        config_file: Some(config()),
        ..SshOptions::default()
    })
}

fn run(line: &str) -> RunOutput {
    transport()
        .run(HOST, line, TIMEOUT, &AtomicBool::new(false))
        .unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn text(out: &RunOutput) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned() + &out.stderr
}

fn probe() -> Capabilities {
    robotou_remote::probe::run(&transport(), HOST, TIMEOUT, &AtomicBool::new(false)).unwrap()
}

/// `ssh -tt win -- <line>` in a pseudo-terminal, as robotou's terminal pane runs it.
struct Attach {
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    output: Receiver<Vec<u8>>,
    seen: Vec<u8>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl Attach {
    fn start(line: &str) -> Attach {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut cmd = CommandBuilder::new("ssh");
        cmd.arg("-F");
        cmd.arg(config());
        cmd.args(["-o", "BatchMode=yes", "-tt", HOST, "--", line]);
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let (tx, output) = channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Attach {
            child,
            writer: pair.master.take_writer().unwrap(),
            output,
            seen: Vec::new(),
            _master: pair.master,
        }
    }

    fn send(&mut self, keys: &str) {
        self.writer.write_all(keys.as_bytes()).unwrap();
        self.writer.flush().unwrap();
    }

    fn wait_for(&mut self, want: &str) {
        let start = Instant::now();
        while !String::from_utf8_lossy(&self.seen).contains(want) {
            assert!(
                start.elapsed() < TIMEOUT,
                "no {want:?} in {:?}",
                String::from_utf8_lossy(&self.seen)
            );
            if let Ok(chunk) = self.output.recv_timeout(Duration::from_millis(200)) {
                // ConPTY asks where the cursor is and waits for the answer, as a terminal gives.
                let asks = chunk.windows(4).filter(|w| w == b"\x1b[6n").count();
                for _ in 0..asks {
                    self.send("\x1b[1;1R");
                }
                self.seen.extend(chunk);
            }
        }
    }

    /// The connection goes, as when a network drops: the host's shell must stay.
    fn drop_connection(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < TIMEOUT, "{what}");
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
#[ignore = "needs a Windows SSH server (CI)"]
fn a_host_without_the_key_takes_a_password() {
    ssh_login::takes_a_password(&config(), "win-password");
}

#[test]
#[ignore = "needs a Windows SSH server (CI)"]
fn a_new_hosts_key_is_trusted_once_the_user_says_so() {
    ssh_login::trusts_a_new_host(&config(), "win-new");
}

#[test]
#[ignore = "needs a Windows SSH server (CI)"]
fn a_key_with_a_passphrase_is_unlocked() {
    ssh_login::unlocks_a_key(&config(), "win-locked");
}

#[test]
#[ignore = "needs a Windows SSH server (CI)"]
fn a_windows_host_keeps_terminals_and_serves_files() {
    // What the Windows probe prints, for when it is not understood.
    let raw = run(&robotou_remote::windows::probe_command());
    eprintln!("windows probe: {:?}\n{}", raw.status, text(&raw));
    // The POSIX probe fails there; the Windows one answers.
    let caps = probe();
    assert!(caps.is_windows(), "{caps:?}");
    assert_eq!(caps.arch, "x86_64");
    assert!(
        caps.home.starts_with('/') && caps.home.contains(':'),
        "{caps:?}"
    );
    assert_eq!(caps.server, None, "{caps:?}");
    let target = robotou_remote::deploy::target_for(&caps).unwrap();
    assert_eq!(target, "x86_64-pc-windows-msvc");

    // Files over SFTP, with drive paths.
    let project = format!("{}/robotou-test-project", caps.home);
    {
        let mut sftp = Sftp::spawn(transport().sftp_command(HOST).unwrap()).unwrap();
        let client = sftp.client();
        if client.stat(&project).is_err() {
            client.mkdir(&project, 0o755).unwrap();
        }
        let file = format!("{project}/hello.txt");
        client
            .write_file(&file, b"hi there\n", 0o644, true)
            .unwrap();
        assert_eq!(client.read_file(&file, 1 << 20).unwrap(), b"hi there\n");
        let names: Vec<String> = client
            .read_dir(&project)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(names.iter().any(|n| n == "hello.txt"), "{names:?}");
    }

    // Install this build as `remote server install` does.
    let exe = std::fs::read(env!("CARGO_BIN_EXE_robotou")).unwrap();
    let digest = format!("{:x}", sha2::Sha256::digest(&exe));
    let t = transport();
    let installed = robotou_remote::deploy::install(
        &t,
        || Sftp::spawn(t.sftp_command(HOST)?),
        HOST,
        &caps.home,
        true,
        &exe,
        &digest,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(
        installed,
        robotou_remote::deploy::reported_path(&caps.home, true)
    );
    let caps = probe();
    assert_eq!(caps.server.as_deref(), Some(installed.as_str()), "{caps:?}");
    let server = installed.clone();

    // A terminal kept by the server, in the project folder.
    let dir = native_path(&project);
    let attach = format!(
        "cd /d {} && {}",
        cmd_quote(&dir),
        cmd_call(&server, &["server", "attach", "win-kept", "--cwd", &dir])
    );
    let list = || {
        let out = run(&format!("{} 2>nul", cmd_call(&server, &["server", "list"])));
        robotou_core::sessions::parse_list(&text(&out))
    };
    let mut first = Attach::start(&attach);
    // The host's default shell is pwsh when installed, else cmd.exe: `cmd /c` behaves the same in
    // both, and `1042` appears only as output, never in the typed line.
    first.send("cmd /c set /a 6*7+1000\r");
    first.wait_for("1042");
    first.send("cmd /c cd\r");
    first.wait_for("robotou-test-project");
    first.drop_connection();
    wait_until("the shell is not kept, unshown, on the host", || {
        list()
            .iter()
            .any(|s| s.name == "win-kept" && s.clients == 0)
    });
    let mut again = Attach::start(&attach);
    again.wait_for("1042");
    again.drop_connection();

    // The project's files through the server (`server stdio` over `ssh`, run by `cmd`): drive
    // paths, a conflict-checked save and the search, which SFTP could not do here.
    {
        use robotou_core::workspace_fs::{FileSystemBackend, RelPath};
        use robotou_remote::{Base, RemoteFiles, ServerFiles, StoreError};
        let files = ServerFiles::connect(transport(), HOST, &server, &project).unwrap();
        let names: Vec<String> = files
            .list_dir(&RelPath::root())
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert!(names.iter().any(|n| n == "hello.txt"), "{names:?}");
        let hello = RelPath::parse("hello.txt").unwrap();
        let fetched = files.fetch(&hello, 1 << 20).unwrap();
        assert_eq!(fetched.data, b"hi there\n");
        files
            .store(&hello, b"hi again\n", Base::Version(fetched.version))
            .unwrap();
        assert!(matches!(
            files.store(&hello, b"late\n", Base::Version(fetched.version)),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(files.fetch(&hello, 1 << 20).unwrap().data, b"hi again\n");
        let found = files
            .search(&RelPath::root(), "again", 10)
            .expect("the server searches")
            .unwrap();
        assert!(found.starts_with("hello.txt:1:"), "{found}");

        // Git through the same connection (M8-4): started by the server in the project.
        {
            use robotou_git::GitHost as _;
            let cache = tempfile::tempdir().unwrap();
            let link = files.host_link().expect("the server's connection");
            let git = robotou_remote::git::HostGit::through_server(link, cache.path(), &project);
            assert!(git.available());
            let out = git.run(cache.path(), &["init", "-q"]).unwrap();
            assert_eq!(
                out.code,
                Some(0),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(git.toplevel(cache.path()).as_deref(), Some(cache.path()));
            let out = git
                .run(
                    cache.path(),
                    &["status", "--porcelain", "--untracked-files=all"],
                )
                .unwrap();
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("?? hello.txt"),
                "{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        // A program talking over its standard streams, as language servers and gdb do (M8-4b).
        {
            use std::io::{Read as _, Write as _};
            let link = files.host_link().expect("the server's connection");
            let echo: Vec<String> = ["findstr", "^"].map(String::from).to_vec();
            let mut started =
                robotou_remote::server_process::start_on_host(&link, &echo, &project, true)
                    .unwrap();
            started
                .stdin
                .write_all(b"Content-Length: 2\r\n\r\n{}\n")
                .unwrap();
            drop(started.stdin);
            let mut out = Vec::new();
            started.stdout.read_to_end(&mut out).unwrap();
            assert!(
                String::from_utf8_lossy(&out).contains("Content-Length: 2"),
                "{out:?}"
            );
        }

        // A terminal on the host shown through the same connection (M8-5), kept when hidden.
        {
            use robotou_term::session::{use_host, TermSession, HOST_PROGRAM};
            let link = files.host_link().expect("the server's connection");
            let dial = std::sync::Arc::clone(&link);
            use_host(Some(std::sync::Arc::new(move || {
                dial.client().map(|(client, _)| client)
            })));
            let args = [
                "m8-5-term".to_string(),
                robotou_remote::windows::native_path(&project),
            ];
            let here = std::env::temp_dir();
            let mut term =
                TermSession::spawn_argv("t", &here, (24, 80), HOST_PROGRAM, &args).unwrap();
            term.write(b"echo robotou-m8-5-ok\r").unwrap();
            let since = std::time::Instant::now();
            while term
                .screen_with(|s| s.contents())
                .matches("robotou-m8-5-ok")
                .count()
                < 2
            {
                assert!(
                    since.elapsed() < std::time::Duration::from_secs(30),
                    "{}",
                    term.screen_with(|s| s.contents())
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            drop(term);
            let (client, _) = link.client().unwrap();
            let since = std::time::Instant::now();
            while !client
                .list()
                .unwrap()
                .iter()
                .any(|s| s.name == "m8-5-term" && s.clients == 0)
            {
                assert!(since.elapsed() < std::time::Duration::from_secs(10));
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            client.kill("m8-5-term").unwrap();
            use_host(None);
        }

        // A port forwarded through the same connection (M8-5f): the host's own sshd answers.
        {
            use std::io::Read as _;
            let link = files.host_link().expect("the server's connection");
            let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let local = free.local_addr().unwrap().port();
            drop(free);
            let rule =
                robotou_remote::forward::ForwardRule::parse(&format!("{local}:127.0.0.1:22"))
                    .unwrap();
            let mut forward = robotou_remote::forward::Forward::through_server(link, rule).unwrap();
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", local)).unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .unwrap();
            let mut banner = [0u8; 8];
            stream.read_exact(&mut banner).unwrap();
            assert_eq!(&banner, b"SSH-2.0-");
            drop(stream);
            forward.stop();
        }

        // A kept job outlives the connection that started it (M8-5b).
        {
            let first = robotou_remote::HostLink::over_ssh(transport(), HOST, &server, true);
            let (client, _) = first.client().unwrap();
            let argv: Vec<String> = [
                "cmd",
                "/c",
                "echo before& ping -n 4 127.0.0.1 >nul& echo after& exit 5",
            ]
            .map(String::from)
            .to_vec();
            let job = client
                .job_start(
                    &argv,
                    &robotou_remote::windows::native_path(&project),
                    &Default::default(),
                    "kept",
                    "/test",
                )
                .unwrap();
            drop(client);
            // The ssh process goes, as when the network does.
            drop(first);
            let again = robotou_remote::HostLink::over_ssh(transport(), HOST, &server, true);
            let (client, _) = again.client().unwrap();
            let (channel, _) = client.job_attach(&job, 0, true).unwrap();
            let mut out = Vec::new();
            let how = loop {
                match channel.recv().unwrap() {
                    Some(robotou_server::ChannelEvent::Data(bytes)) => {
                        out.extend_from_slice(&bytes)
                    }
                    Some(robotou_server::ChannelEvent::Closed(how)) => break how,
                    None => panic!("the connection ended"),
                }
            };
            let text = String::from_utf8_lossy(&out);
            assert!(
                text.contains("before") && text.contains("after"),
                "{text:?}"
            );
            assert_eq!(how.code, Some(5));
            client.job_forget(&job).unwrap();
        }
    }

    // An upgrade (`remote server install` again) while the server, and the terminal it keeps,
    // run from the installed `.exe`: the old one is moved aside, the terminal goes on, and
    // `remove` below takes the moved one away too.
    let again = robotou_remote::deploy::install(
        &t,
        || Sftp::spawn(t.sftp_command(HOST)?),
        HOST,
        &caps.home,
        true,
        &exe,
        &digest,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(again, installed);
    assert!(
        list().iter().any(|s| s.name == "win-kept"),
        "the terminal runs on"
    );

    // Ended as `quit` ends a remote workspace's terminals.
    let out = run(&format!(
        "{} 2>nul",
        cmd_call(&server, &["server", "kill", "win-kept"])
    ));
    assert_eq!(out.status, Some(0), "{}", text(&out));
    wait_until("the shell ends", || {
        list().iter().all(|s| s.name != "win-kept")
    });

    // `remote server remove`.
    let out = run(&robotou_remote::deploy::uninstall_command(&caps.home, true));
    assert_eq!(out.status, Some(0), "uninstall: {}", text(&out));
    assert!(text(&out).contains("robotou.exe"), "{}", text(&out));
    assert_eq!(probe().server, None);
    let out = run(r#"if exist "%USERPROFILE%\.robotou" (echo left) else (echo gone)"#);
    assert_eq!(text(&out).trim(), "gone");
    let out = run(&format!("rmdir /s /q {}", cmd_quote(&dir)));
    assert_eq!(out.status, Some(0), "{}", text(&out));
}

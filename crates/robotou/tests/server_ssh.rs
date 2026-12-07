//! The terminal server on an SSH host: a shell started through `ssh -tt <host> robotou server
//! attach` keeps running when the connection drops, and the next connection shows it again.
//! Against the throwaway SSH servers of `ci/sshd/start.sh`; ignored by default and run in CI's
//! "SSH servers" job (Linux):
//!
//! ```sh
//! ci/sshd/start.sh "$DIR"
//! ROBOTOU_TEST_SSHD_CONFIG="$DIR/ssh_config" cargo test -p robotou --test server_ssh -- --ignored
//! ```

#![cfg(unix)]

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, PtySize};
use robotou_remote::{OpenSsh, Sftp, SshOptions};

const TIMEOUT: Duration = Duration::from_secs(30);
const HOST: &str = "alpha";
/// Where robotou looks for the server on a host.
const REMOTE_EXE: &str = ".robotou/bin/robotou";

fn config() -> PathBuf {
    std::env::var_os("ROBOTOU_TEST_SSHD_CONFIG")
        .expect("set ROBOTOU_TEST_SSHD_CONFIG to the ssh_config ci/sshd/start.sh wrote")
        .into()
}

/// `ssh -F <config> alpha -- <command>`, fed `input`: its exit code and output.
fn ssh(command: &str, input: &[u8]) -> (i32, String) {
    let mut child = Command::new("ssh")
        .arg("-F")
        .arg(config())
        .args(["-o", "BatchMode=yes", HOST, "--", command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr),
    )
}

/// `ssh -tt alpha -- ~/.robotou/bin/robotou server attach <name>` in a PTY, as robotou's
/// terminal pane runs it.
struct Attach {
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    output: Receiver<Vec<u8>>,
    seen: Vec<u8>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl Attach {
    fn start(name: &str) -> Attach {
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
        cmd.args(["-o", "BatchMode=yes", "-tt", HOST, "--"]);
        cmd.arg(format!(
            "{REMOTE_EXE} server attach {name} --cwd /home/robotou --shell /bin/sh"
        ));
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

    fn send(&mut self, text: &str) {
        self.writer.write_all(text.as_bytes()).unwrap();
        self.writer.flush().unwrap();
    }

    fn wait_for(&mut self, needle: &str) {
        let start = Instant::now();
        while !String::from_utf8_lossy(&self.seen).contains(needle) {
            let left = TIMEOUT.saturating_sub(start.elapsed());
            match self.output.recv_timeout(left) {
                Ok(bytes) => self.seen.extend_from_slice(&bytes),
                Err(_) => panic!(
                    "no {needle:?}; saw {:?}",
                    String::from_utf8_lossy(&self.seen)
                ),
            }
        }
    }

    /// The connection drops: ssh is killed, as when the network goes.
    fn drop_connection(mut self) {
        self.child.kill().unwrap();
        let _ = self.child.wait();
    }
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < TIMEOUT, "{what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn host_sessions() -> Vec<robotou_core::sessions::KeptSession> {
    let (_, out) = ssh(&format!("{REMOTE_EXE} server list"), b"");
    robotou_core::sessions::parse_list(&out)
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn a_host_shell_outlives_a_dropped_connection() {
    // Install this build as `remote server install` does: over SFTP, checked on the host.
    let exe = std::fs::read(env!("CARGO_BIN_EXE_robotou")).unwrap();
    let transport = OpenSsh::new(SshOptions {
        config_file: Some(config()),
        ..SshOptions::default()
    });
    let installed = robotou_remote::deploy::install(
        &transport,
        || Sftp::spawn(transport.sftp_command(HOST)?),
        HOST,
        "/home/robotou",
        false,
        &exe,
        &sha256(&exe),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(installed, format!("/home/robotou/{REMOTE_EXE}"));

    // The probe finds it.
    let caps = robotou_remote::probe::run(
        &transport,
        HOST,
        Duration::from_secs(30),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(
        caps.server.as_deref(),
        Some(format!("/home/robotou/{REMOTE_EXE}").as_str()),
        "{caps:?}"
    );

    let mut first = Attach::start("ssh-kept");
    first.send("echo kept-$((6*7))\r");
    first.wait_for("kept-42");
    first.drop_connection();

    wait_until("the shell is not running unshown on the host", || {
        host_sessions()
            .iter()
            .any(|s| s.name == "ssh-kept" && s.clients == 0)
    });

    let mut again = Attach::start("ssh-kept");
    again.wait_for("kept-42");
    again.drop_connection();

    // A workspace's files through the server: one `ssh -T … server stdio` connection.
    files_through_the_server(&transport, &installed);
    git_through_the_server(&transport, &installed);

    // The connection a workspace opens on (M8-6): probe, then the server's link.
    let conn = connect(&transport);
    let robotou_remote::ConnectionState::Connected(caps) = conn.state() else {
        panic!("{:?}", conn.state());
    };
    assert_eq!(caps.server.as_deref(), Some(installed.as_str()));
    let link = conn.link().expect("a link to the host's server");
    let (client, _) = link.client().unwrap();
    assert_eq!(client.info().unwrap().home, "/home/robotou");
    drop((client, link, conn));

    // `remote server remove`: the server stops and robotou is gone from the host.
    let (code, out) = ssh(
        &robotou_remote::deploy::uninstall_command("/home/robotou", false),
        b"",
    );
    assert_eq!(code, 0, "uninstall: {out}");
    assert!(out.contains(REMOTE_EXE), "{out}");
    let (code, out) = ssh(
        "test -e .robotou || test -e .local/share/robotou/run || echo gone",
        b"",
    );
    assert_eq!((code, out.trim()), (0, "gone"));
    let caps = robotou_remote::probe::run(
        &transport,
        HOST,
        Duration::from_secs(30),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(caps.server, None, "{caps:?}");
    // Without the server the workspace does not open: the connection says so.
    let conn = connect(&transport);
    assert!(
        matches!(conn.state(), robotou_remote::ConnectionState::NoServer(_)),
        "{:?}",
        conn.state()
    );
    assert!(conn.state().label().contains("remote server install"));
}

/// A host that refuses the key is asked about, a wrong password is not kept, and the right one
/// also serves the runs after it. robotou itself is the helper `ssh` asks.
#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn a_host_without_the_key_takes_a_password() {
    use robotou_remote::{Askpass, Connection, ConnectionState, SshError};
    use std::sync::Arc;

    const HOST: &str = "alpha-password";
    let password = std::fs::read_to_string(config().with_file_name("password")).unwrap();
    let askpass = Arc::new(Askpass::new(env!("CARGO_BIN_EXE_robotou").into()));
    let transport = OpenSsh::new(SshOptions {
        config_file: Some(config()),
        askpass: Some(Arc::clone(&askpass)),
        ..SshOptions::default()
    });
    let mut conn = Connection::new(HOST, Arc::new(transport.clone()));
    let mut connect = || {
        conn.connect();
        wait_until("the connection settles", || {
            conn.poll();
            conn.state() != &ConnectionState::Connecting
        });
        conn.state().clone()
    };
    let refused = |state: &ConnectionState| {
        matches!(
            state,
            ConnectionState::AuthRequired(SshError::AuthRequired(_))
        )
    };

    let state = connect();
    assert!(refused(&state), "{state:?}");
    let wanted = askpass.take_wanted(HOST).expect("a password is wanted");
    assert!(wanted.who.starts_with("robotou-pw@"), "{wanted:?}");
    assert!(!wanted.wrong);

    askpass.set(HOST, &wanted.who, "not it".to_string().into());
    let state = connect();
    assert!(refused(&state), "{state:?}");
    assert!(askpass.take_wanted(HOST).expect("wanted again").wrong);

    askpass.set(HOST, &wanted.who, password.into());
    let state = connect();
    let ConnectionState::Connected(caps) = &state else {
        panic!("{state:?}");
    };
    assert_eq!(caps.home, "/home/robotou-pw");
    assert_eq!(askpass.take_wanted(HOST), None);
    // Files are a run of `ssh` of their own.
    Sftp::spawn(transport.sftp_command(HOST).unwrap()).unwrap();

    // An unknown host key is still refused, never put to the helper's user.
    let mut unknown = Connection::new("alpha-unknown", Arc::new(transport));
    unknown.connect();
    wait_until("the connection settles", || {
        unknown.poll();
        unknown.state() != &ConnectionState::Connecting
    });
    assert!(
        matches!(
            unknown.state(),
            ConnectionState::AuthRequired(SshError::HostKeyUnknown(_))
        ),
        "{:?}",
        unknown.state()
    );
}

/// What this machine's `ssh` says and asks its helper on the way to `host`, for a failed test.
fn what_ssh_asks(host: &str) -> String {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("ask");
    std::fs::write(&helper, "#!/bin/sh\necho \"ASKED [$1]\" >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let out = Command::new("ssh")
        .arg("-v")
        .arg("-F")
        .arg(config())
        .args(["-o", "BatchMode=no", host, "true"])
        .env("SSH_ASKPASS", &helper)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A host that is not in `known_hosts` is asked about, and `ssh` adds the key the user trusted, not
/// another one.
#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn a_new_hosts_key_is_trusted_once_the_user_says_so() {
    use robotou_remote::{Askpass, Connection, ConnectionState, NewKey, SshError};
    use std::sync::Arc;

    const HOST: &str = "alpha-new";
    let known = config().with_file_name("known_new");
    let _ = std::fs::remove_file(&known);
    let askpass = Arc::new(Askpass::new(env!("CARGO_BIN_EXE_robotou").into()));
    let transport = OpenSsh::new(SshOptions {
        config_file: Some(config()),
        askpass: Some(Arc::clone(&askpass)),
        ..SshOptions::default()
    });
    let mut conn = Connection::new(HOST, Arc::new(transport));
    let mut connect = || {
        conn.connect();
        wait_until("the connection settles", || {
            conn.poll();
            conn.state() != &ConnectionState::Connecting
        });
        conn.state().clone()
    };
    let unknown = |state: &ConnectionState| {
        matches!(
            state,
            ConnectionState::AuthRequired(SshError::HostKeyUnknown(_))
        )
    };

    let state = connect();
    assert!(unknown(&state), "{state:?}");
    let key = askpass
        .take_new_key(HOST)
        .unwrap_or_else(|| panic!("no key to trust: {state:?}\n{}", what_ssh_asks(HOST)));
    assert!(key.fingerprint.starts_with("SHA256:"), "{key:?}");

    let other = NewKey {
        fingerprint: "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
        ..key.clone()
    };
    askpass.trust(HOST, other);
    let state = connect();
    assert!(unknown(&state), "{state:?}");
    assert!(!known.exists() || std::fs::read(&known).unwrap().is_empty());

    askpass.trust(HOST, key);
    let state = connect();
    assert!(matches!(state, ConnectionState::Connected(_)), "{state:?}");
    let added = std::fs::read_to_string(&known).unwrap();
    assert!(added.contains("ssh-ed25519"), "{added:?}");
}

/// A connection to the host that links to its server over `ssh … server stdio`, as the app's,
/// once it has settled.
fn connect(transport: &OpenSsh) -> robotou_remote::Connection {
    let ssh = transport.clone();
    let linker: robotou_remote::connection::Linker =
        std::sync::Arc::new(move |destination, caps| {
            let server = caps.server.as_deref().unwrap();
            let link = std::sync::Arc::new(robotou_remote::HostLink::over_ssh(
                ssh.clone(),
                destination,
                server,
                caps.is_windows(),
            ));
            link.client()?;
            Ok(Some(link))
        });
    let mut conn = robotou_remote::Connection::new(HOST, std::sync::Arc::new(transport.clone()))
        .with_linker(linker);
    conn.connect();
    wait_until("the connection settles", || {
        conn.poll();
        conn.state() != &robotou_remote::ConnectionState::Connecting
    });
    conn
}

/// Git in a project on the host through its server (M8-4), as the git panel uses it.
fn git_through_the_server(transport: &OpenSsh, server: &str) {
    use robotou_git::GitRepo;
    use robotou_remote::Transport;

    let run = |command: &str| {
        let out = transport
            .run(
                HOST,
                command,
                Duration::from_secs(30),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(out.status, Some(0), "{command}: {}", out.stderr);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let home = run("printf %s \"$HOME\"");
    let root = format!("{home}/robotou-git-test");
    run(&format!(
        "rm -rf {root} && mkdir -p {root} && cd {root} && git init -q && \
         git config user.name Robotou && git config user.email robotou@test.invalid && \
         printf 'one\\n' > tracked.txt && git add tracked.txt && git commit -q -m first && \
         printf 'two\\n' >> tracked.txt && printf 'new\\n' > 'new file.txt'"
    ));

    // The local stand-in for the root: the cache root of a remote workspace.
    let local = std::env::temp_dir().join(format!("robotou-git-cache-{}", std::process::id()));
    std::fs::create_dir_all(&local).unwrap();
    let link = std::sync::Arc::new(robotou_remote::HostLink::over_ssh(
        transport.clone(),
        HOST,
        server,
        false,
    ));
    let host = std::sync::Arc::new(robotou_remote::git::HostGit::through_server(
        link, &local, &root,
    ));
    let repo = GitRepo::discover_with(&local, host).expect("a repository on the host");
    assert_eq!(repo.root, local);

    let mut changes: Vec<String> = repo
        .status()
        .unwrap()
        .into_iter()
        .map(|c| c.path.to_string_lossy().into_owned())
        .collect();
    changes.sort();
    let diff = repo.diff_file(&local.join("tracked.txt"), false).unwrap();
    let untracked = repo.diff_file(&local.join("new file.txt"), false).unwrap();
    repo.stage(&[local.join("tracked.txt"), local.join("new file.txt")])
        .unwrap();
    repo.commit("second: it's \"quoted\"").unwrap();
    let log = repo.log(10).unwrap();
    let after = repo.status().unwrap();
    let marks_before = log.len();
    run(&format!("rm -rf {root}"));
    let _ = std::fs::remove_dir_all(&local);

    assert_eq!(changes, ["new file.txt", "tracked.txt"]);
    assert!(diff.contains("+two"), "{diff}");
    assert!(
        untracked.contains("+new"),
        "an untracked file shows as new: {untracked}"
    );
    assert_eq!(marks_before, 2);
    assert_eq!(log[0].subject, "second: it's \"quoted\"");
    assert!(after.is_empty(), "{after:?}");
}

/// The host's own `sha256sum`, run here.
/// Lists, fetches, saves (with the conflict check) and searches a project on the host through
/// its server.
fn files_through_the_server(transport: &OpenSsh, server: &str) {
    use robotou_core::workspace_fs::{FileSystemBackend, RelPath};
    use robotou_remote::{Base, RemoteFiles, ServerFiles, StoreError};
    let root = "/home/robotou/robotou-server-files";
    let (code, out) = ssh(
        &format!(
            "rm -rf {root} && mkdir -p {root}/src {root}/target && \
             printf 'target/\\n' > {root}/.gitignore && \
             printf 'fn main() {{}}\\n' > {root}/src/main.rs"
        ),
        b"",
    );
    assert_eq!(code, 0, "{out}");
    let files = ServerFiles::connect(transport.clone(), HOST, server, root).unwrap();
    let mut names: Vec<_> = files
        .list_dir(&RelPath::root())
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    assert_eq!(
        names,
        [".gitignore", "src"],
        "target/ is ignored on the host"
    );
    let main = RelPath::parse("src/main.rs").unwrap();
    let fetched = files.fetch(&main, 1 << 20).unwrap();
    assert_eq!(fetched.data, b"fn main() {}\n");
    let saved = files
        .store(
            &main,
            b"fn main() { run() }\n",
            Base::Version(fetched.version),
        )
        .unwrap();
    assert!(matches!(
        files.store(&main, b"late\n", Base::Version(fetched.version)),
        Err(StoreError::Conflict(_))
    ));
    let (_, out) = ssh(&format!("cat {root}/src/main.rs"), b"");
    assert_eq!(out, "fn main() { run() }\n");
    assert_eq!(saved.size, out.len() as u64);
    let found = files
        .search(&RelPath::root(), "run\\(\\)", 10)
        .expect("the server searches")
        .unwrap();
    assert!(found.starts_with("src/main.rs:1:"), "{found}");
    let mut all = files.list_files(100).unwrap();
    all.sort();
    assert_eq!(
        all.iter().map(RelPath::as_str).collect::<Vec<_>>(),
        [".gitignore", "src/main.rs"]
    );

    // Git through the same connection (M8-4): started by the server in the project.
    {
        use robotou_git::GitHost as _;
        let cache = tempfile::tempdir().unwrap();
        let link = files.host_link().expect("the server's connection");
        let git = robotou_remote::git::HostGit::through_server(link, cache.path(), root);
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
            String::from_utf8_lossy(&out.stdout).contains("?? src/main.rs"),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // A program talking over its standard streams, as language servers and gdb do (M8-4b).
    {
        use std::io::{Read as _, Write as _};
        let link = files.host_link().expect("the server's connection");
        let echo: Vec<String> = ["cat"].map(String::from).to_vec();
        let mut started =
            robotou_remote::server_process::start_on_host(&link, &echo, root, false).unwrap();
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
        let args = ["m8-5-term".to_string(), root.to_string()];
        let here = std::env::temp_dir();
        let mut term = TermSession::spawn_argv("t", &here, (24, 80), HOST_PROGRAM, &args).unwrap();
        term.write(b"echo robotou-m8-5-ok\r");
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
            robotou_remote::forward::ForwardRule::parse(&format!("{local}:127.0.0.1:22")).unwrap();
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
        let first = robotou_remote::HostLink::over_ssh(transport.clone(), HOST, server, false);
        let (client, _) = first.client().unwrap();
        let argv: Vec<String> = ["sh", "-c", "echo before; sleep 3; echo after; exit 5"]
            .map(String::from)
            .to_vec();
        let job = client
            .job_start(&argv, root, &Default::default(), "kept", "/test")
            .unwrap();
        drop(client);
        // The ssh process goes, as when the network does.
        drop(first);
        let again = robotou_remote::HostLink::over_ssh(transport.clone(), HOST, server, false);
        let (client, _) = again.client().unwrap();
        let (channel, _) = client.job_attach(&job, 0, true).unwrap();
        let mut out = Vec::new();
        let how = loop {
            match channel.recv().unwrap() {
                Some(robotou_server::ChannelEvent::Data(bytes)) => out.extend_from_slice(&bytes),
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
    ssh(&format!("rm -rf {root}"), b"");
}

fn sha256(data: &[u8]) -> String {
    let mut child = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(data).unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

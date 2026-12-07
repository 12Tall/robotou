//! Logging in when `ssh` asks something, with robotou itself as the helper it asks: the same checks
//! from a Linux client (`server_ssh`) and a Windows one (`windows_ssh`).

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use robotou_remote::{
    Askpass, Connection, ConnectionState, NewKey, OpenSsh, Sftp, SshError, SshOptions,
};

/// One login with a code at a time: the host's authenticator writes its file at each, and refuses when
/// another login changed it meanwhile.
#[cfg(unix)]
static CODES: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A connection to one host of the config, and the helper's side of it.
struct Login {
    askpass: Arc<Askpass>,
    ssh: OpenSsh,
    conn: Connection,
}

impl Login {
    fn new(config: &Path, host: &str) -> Login {
        let askpass = Arc::new(Askpass::new(env!("CARGO_BIN_EXE_robotou").into()));
        let ssh = OpenSsh::new(SshOptions {
            config_file: Some(config.to_path_buf()),
            askpass: Some(Arc::clone(&askpass)),
            ..SshOptions::default()
        });
        Login {
            askpass,
            conn: Connection::new(host, Arc::new(ssh.clone())),
            ssh,
        }
    }

    /// As [`Login::new`], with the connection the app makes: `ssh` probes the host and connects to
    /// its server.
    #[cfg(unix)]
    fn linked(config: &Path, host: &str) -> Login {
        let mut login = Login::new(config, host);
        login.conn = Connection::new(host, Arc::new(login.ssh.clone())).with_ssh(login.ssh.clone());
        login
    }

    fn connect(&mut self) -> ConnectionState {
        self.conn.connect();
        let start = Instant::now();
        while self.conn.state() == &ConnectionState::Connecting {
            assert!(start.elapsed() < Duration::from_secs(60), "no result");
            std::thread::sleep(Duration::from_millis(50));
            self.conn.poll();
        }
        self.conn.state().clone()
    }

    /// Connects, answering the code it is asked for.
    #[cfg(unix)]
    fn connect_with_code(&mut self, host: &str, code: &str) -> ConnectionState {
        self.conn.connect();
        let start = Instant::now();
        while self.conn.state() == &ConnectionState::Connecting {
            assert!(start.elapsed() < Duration::from_secs(60), "no result");
            if let Some(asked) = self.askpass.code_asked(host) {
                assert!(asked.who.starts_with("robotou-code@"), "{asked:?}");
                assert_eq!(asked.prompt, "Verification code:");
                self.askpass
                    .give_code(&asked, Some(code.to_string().into()));
            }
            std::thread::sleep(Duration::from_millis(50));
            self.conn.poll();
        }
        self.conn.state().clone()
    }
}

/// What this machine's `ssh` says on the way to `host`, for a failed test. The helper has nobody to
/// ask, so it answers nothing.
fn what_ssh_says(config: &Path, host: &str) -> String {
    let out = Command::new("ssh")
        .arg("-v")
        .arg("-F")
        .arg(config)
        .args(["-o", "BatchMode=no", "-o", "NumberOfPasswordPrompts=1"])
        .args([host, "exit"])
        .env("SSH_ASKPASS", env!("CARGO_BIN_EXE_robotou"))
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("ROBOTOU_ASKPASS", "0 none")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// `host` refuses the key: its password is asked for, a wrong one is not kept, and the right one (in
/// the file `password` next to `config`) also serves the runs after it.
pub fn takes_a_password(config: &Path, host: &str) {
    let refused = |state: &ConnectionState| {
        matches!(
            state,
            ConnectionState::AuthRequired(SshError::AuthRequired(_))
        )
    };
    let password = std::fs::read_to_string(config.with_file_name("password")).unwrap();
    let mut login = Login::new(config, host);

    let state = login.connect();
    assert!(
        refused(&state),
        "{state:?}\n{}",
        what_ssh_says(config, host)
    );
    let wanted = login.askpass.take_wanted(host).unwrap_or_else(|| {
        panic!(
            "no password is wanted: {state:?}\n{}",
            what_ssh_says(config, host)
        )
    });
    assert!(wanted.who.starts_with("robotou-pw@"), "{wanted:?}");
    assert!(!wanted.wrong);

    login
        .askpass
        .set(host, &wanted.who, "not it".to_string().into());
    let state = login.connect();
    assert!(refused(&state), "{state:?}");
    let again = login.askpass.take_wanted(host).expect("wanted again");
    assert!(again.wrong);

    login
        .askpass
        .set(host, &wanted.who, password.trim().to_string().into());
    let state = login.connect();
    let ConnectionState::Connected(caps) = &state else {
        panic!("{state:?}\n{}", what_ssh_says(config, host));
    };
    assert!(caps.home.contains("robotou-pw"), "{caps:?}");
    assert_eq!(login.askpass.take_wanted(host), None);
    // Files are a run of `ssh` of their own.
    Sftp::spawn(login.ssh.sftp_command(host).unwrap()).unwrap();
}

/// `host` is not in its `known_hosts` (the file `known_new` next to `config`): it is asked about, and
/// `ssh` adds the key the user trusted, not another one.
pub fn trusts_a_new_host(config: &Path, host: &str) {
    let unknown = |state: &ConnectionState| {
        matches!(
            state,
            ConnectionState::AuthRequired(SshError::HostKeyUnknown(_))
        )
    };
    let known = config.with_file_name("known_new");
    let _ = std::fs::remove_file(&known);
    let mut login = Login::new(config, host);

    let state = login.connect();
    assert!(
        unknown(&state),
        "{state:?}\n{}",
        what_ssh_says(config, host)
    );
    let key = login.askpass.take_new_key(host).unwrap_or_else(|| {
        panic!(
            "no key to trust: {state:?}\n{}",
            what_ssh_says(config, host)
        )
    });
    assert!(key.fingerprint.starts_with("SHA256:"), "{key:?}");

    let other = NewKey {
        fingerprint: "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
        ..key.clone()
    };
    login.askpass.trust(host, other);
    let state = login.connect();
    assert!(unknown(&state), "{state:?}");
    assert!(!known.exists() || std::fs::read(&known).unwrap().is_empty());

    login.askpass.trust(host, key);
    let state = login.connect();
    assert!(matches!(state, ConnectionState::Connected(_)), "{state:?}");
    let added = std::fs::read_to_string(&known).unwrap();
    assert!(added.contains("ssh-ed25519"), "{added:?}");
}

/// `host` takes a key with a passphrase (in the file `passphrase` next to `config`): it is asked for,
/// a wrong one is asked for again, and the right one also serves the runs after it.
pub fn unlocks_a_key(config: &Path, host: &str) {
    let passphrase = std::fs::read_to_string(config.with_file_name("passphrase")).unwrap();
    let mut login = Login::new(config, host);
    for (wrong, answer) in [(false, "not it"), (true, passphrase.trim())] {
        let state = login.connect();
        assert!(
            matches!(state, ConnectionState::AuthRequired(_)),
            "{state:?}"
        );
        let wanted = login.askpass.take_wanted(host).unwrap_or_else(|| {
            panic!(
                "no passphrase is wanted: {state:?}\n{}",
                what_ssh_says(config, host)
            )
        });
        assert!(wanted.passphrase, "{wanted:?}");
        assert_eq!(wanted.wrong, wrong, "{wanted:?}");
        login
            .askpass
            .set_passphrase(host, &wanted.who, answer.to_string().into());
    }
    let state = login.connect();
    assert!(
        matches!(state, ConnectionState::Connected(_)),
        "{state:?}\n{}",
        what_ssh_says(config, host)
    );
    assert_eq!(login.askpass.take_wanted(host), None);
    Sftp::spawn(login.ssh.sftp_command(host).unwrap()).unwrap();
}

/// `host` wants a code after the key (those in the file `codes` next to `config`, each good once): the
/// login waits for it, and work nobody waits for does not ask.
#[cfg(unix)]
pub fn takes_a_code(config: &Path, host: &str) {
    let _turn = CODES.lock().unwrap_or_else(|e| e.into_inner());
    let codes = std::fs::read_to_string(config.with_file_name("codes")).unwrap();
    let mut codes = codes.lines();
    let mut login = Login::new(config, host);

    let state = login.connect_with_code(host, "00000000");
    assert!(
        matches!(
            state,
            ConnectionState::AuthRequired(SshError::AuthRequired(_))
        ),
        "{state:?}"
    );
    let state = login.connect_with_code(host, codes.next().unwrap());
    assert!(
        matches!(state, ConnectionState::Connected(_)),
        "{state:?}\n{}",
        what_ssh_says(config, host)
    );
    assert!(Sftp::spawn(login.ssh.sftp_command(host).unwrap()).is_err());
    assert_eq!(login.askpass.code_asked(host), None);
}

/// `host` wants a code after the key and has a robotou server: the app's connection, with the
/// real linker, probes the host and connects to its server with the one code it is given (each
/// is good once), and what the server is asked afterwards needs no second login. The server is
/// this build's robotou, put in the folder `alpha` of the fixture, which the host links to.
#[cfg(unix)]
pub fn takes_one_code_for_the_server(config: &Path, host: &str) {
    use std::os::unix::fs::PermissionsExt;

    let _turn = CODES.lock().unwrap_or_else(|e| e.into_inner());

    let shared = config.with_file_name("alpha").join("robotou");
    std::fs::copy(env!("CARGO_BIN_EXE_robotou"), &shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();

    let codes = std::fs::read_to_string(config.with_file_name("codes")).unwrap();
    let mut codes = codes.lines().skip(1);
    let mut login = Login::linked(config, host);
    let state = login.connect_with_code(host, codes.next().unwrap());
    let ConnectionState::Connected(caps) = &state else {
        panic!("{state:?}\n{}", what_ssh_says(config, host));
    };
    assert!(caps.server.is_some(), "{caps:?}");
    let link = login.conn.link().expect("a link to the server");
    // The server answers on the connection the code opened: nothing new was made.
    let (client, fresh) = link.client().unwrap();
    assert!(!fresh);
    assert!(client.welcome().info.is_some());
    assert_eq!(login.askpass.code_asked(host), None);
}

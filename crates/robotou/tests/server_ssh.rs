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
use robotou_remote::{OpenSsh, SshOptions};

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

fn host_sessions() -> Vec<robotou_core::tmux::TmuxSession> {
    let (_, out) = ssh(&format!("{REMOTE_EXE} server list"), b"");
    robotou_core::tmux::parse_list(&out)
}

#[test]
#[ignore = "needs ci/sshd/start.sh"]
fn a_host_shell_outlives_a_dropped_connection() {
    // Put this build where robotou looks for the server on a host.
    let exe = std::fs::read(env!("CARGO_BIN_EXE_robotou")).unwrap();
    let (code, out) = ssh(
        &format!("mkdir -p .robotou/bin && cat > {REMOTE_EXE}.tmp && chmod 755 {REMOTE_EXE}.tmp && mv {REMOTE_EXE}.tmp {REMOTE_EXE}"),
        &exe,
    );
    assert_eq!(code, 0, "upload: {out}");

    // The probe finds it.
    let transport = OpenSsh::new(SshOptions {
        config_file: Some(config()),
        ..SshOptions::default()
    });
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

    assert_eq!(ssh(&format!("{REMOTE_EXE} server stop"), b"").0, 0);
    wait_until("the host's server did not stop", || {
        ssh(&format!("{REMOTE_EXE} server status"), b"").0 == 3
    });
}

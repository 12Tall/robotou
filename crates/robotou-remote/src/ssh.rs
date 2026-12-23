//! Running commands on a host with the system `ssh`.
//!
//! Every run is non-interactive: a host key that is unknown or changed, or a login that needs
//! something robotou does not have, fails with a clear [`SshError`] instead of a prompt
//! (`BatchMode=yes`, or with [`SshOptions::askpass`] a helper that answers with passwords typed and
//! new host keys trusted by the user). Host key checking is never relaxed. Agent and X11 forwarding are turned off.

use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use robotou_core::t;
use thiserror::Error;

use crate::askpass::{Askpass, RunEnd, Ticket};

/// Connection settings passed to `ssh` on every run.
#[derive(Debug, Clone)]
pub struct SshOptions {
    /// The `ssh` program; `ssh` on PATH by default.
    pub program: PathBuf,
    /// How long `ssh` may take to set up the TCP connection.
    pub connect_timeout: Duration,
    /// Seconds between keep-alive messages once connected.
    pub keepalive_interval: Duration,
    /// Unanswered keep-alives before `ssh` gives up on the connection.
    pub keepalive_count: u32,
    /// An SSH config file to use instead of `~/.ssh/config` (`ssh -F`); tests use their own.
    pub config_file: Option<PathBuf>,
    /// Passwords for hosts that do not take a key, and trust in new hosts; without it both are
    /// refused.
    pub askpass: Option<Arc<Askpass>>,
}

impl Default for SshOptions {
    fn default() -> SshOptions {
        SshOptions {
            program: PathBuf::from("ssh"),
            connect_timeout: Duration::from_secs(10),
            keepalive_interval: Duration::from_secs(15),
            keepalive_count: 3,
            config_file: None,
            askpass: None,
        }
    }
}

/// Why a run did not reach the remote command, or did not finish.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SshError {
    /// No `ssh` program could be started.
    #[error("{}", t!("ssh is not installed or not on PATH"))]
    NotFound,
    /// The destination is not a plain `ssh` destination.
    #[error("{}", t!("invalid ssh destination: {why}", why = .0))]
    BadDestination(String),
    /// The host is not in `known_hosts`. The user must verify and add its key.
    #[error("{}", t!("unknown host key: {why}", why = .0))]
    HostKeyUnknown(String),
    /// The host's key differs from the one in `known_hosts`. Never retried automatically.
    #[error("{}", t!("HOST KEY CHANGED: {why}", why = .0))]
    HostKeyChanged(String),
    /// The login needs something non-interactive mode cannot give (a password, a passphrase, or a
    /// key the server accepts).
    #[error("{}", t!("authentication needed: {why}", why = .0))]
    AuthRequired(String),
    /// The network or name lookup failed; worth retrying later.
    #[error("{}", t!("host unreachable: {why}", why = .0))]
    Unreachable(String),
    /// The run did not finish in time and was stopped.
    #[error("{}", t!("timed out"))]
    TimedOut,
    /// The run was cancelled and stopped.
    #[error("{}", t!("cancelled"))]
    Cancelled,
    /// `ssh` failed for another reason.
    #[error("{}", t!("ssh failed: {why}", why = .0))]
    Failed(String),
}

impl SshError {
    /// Whether trying again later may succeed without the user changing anything.
    pub fn is_transient(&self) -> bool {
        matches!(self, SshError::Unreachable(_) | SshError::TimedOut)
    }
}

pub(crate) fn unanswered_authentication() -> SshError {
    SshError::AuthRequired(t!("ssh needs an answer from the user"))
}

/// The result of a remote command that ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    /// The remote command's exit code; `None` when it was ended by a signal.
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

/// Runs a command line on a host. The real implementation is [`OpenSsh`]; tests use fakes.
pub trait Transport: Send + Sync {
    /// Runs `remote_command` (one line for the remote shell, already quoted) on `destination`.
    /// Stops when `timeout` passes or `cancel` is set.
    fn run(
        &self,
        destination: &str,
        remote_command: &str,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<RunOutput, SshError>;

    /// The system `ssh` behind this transport, when it is one: with it a connection probes the
    /// host and connects to its server in one login ([`crate::login`]). Fakes have none.
    fn open_ssh(&self) -> Option<&OpenSsh> {
        None
    }
}

/// No questions at all: how `ssh` runs unless it can ask robotou for passwords.
const BATCH: &str = "BatchMode=yes";

/// The system OpenSSH client.
#[derive(Debug, Clone, Default)]
pub struct OpenSsh {
    pub options: SshOptions,
    pub(crate) workspace_cache: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    pub workspace_route: Option<crate::route::Workspace>,
    #[cfg(target_os = "linux")]
    pub(crate) measured: Arc<std::sync::Mutex<Option<crate::route::Measurement>>>,
}

impl OpenSsh {
    pub fn new(options: SshOptions) -> OpenSsh {
        OpenSsh {
            options,
            ..Default::default()
        }
    }

    /// Enable address learning only for workspace logins, never arbitrary commands.
    pub fn for_workspaces(mut self) -> Self {
        self.workspace_cache = robotou_core::config::data_dir().map(|dir| dir.join("ssh-ipv6-v1"));
        self
    }

    /// The arguments of one non-interactive run, program name excluded.
    pub fn args(&self, destination: &str, remote_command: &str) -> Vec<String> {
        let mut args = self.common_args(false);
        args.extend(["--".into(), destination.into(), remote_command.into()]);
        args
    }

    /// The arguments of an interactive terminal on `destination` running `remote_command`: as
    /// [`OpenSsh::args`], but with a terminal (`-tt`), since the command is a shell.
    pub fn terminal_args(&self, destination: &str, remote_command: &str) -> Vec<String> {
        let mut args = self.common_args(true);
        args.extend(["--".into(), destination.into(), remote_command.into()]);
        args
    }

    /// The arguments that start the SFTP subsystem on `destination` (`ssh -s <host> sftp`).
    pub fn sftp_args(&self, destination: &str) -> Vec<String> {
        let mut args = self.common_args(false);
        args.extend(["-s".into(), "--".into(), destination.into(), "sftp".into()]);
        args
    }

    /// The `ssh` command that starts the SFTP subsystem on `destination`, for [`crate::Sftp::spawn`].
    pub fn sftp_command(&self, destination: &str) -> Result<Command, SshError> {
        check_destination(destination)?;
        Ok(self
            .command(
                destination,
                self.sftp_args(destination),
                &AtomicBool::new(false),
                false,
            )?
            .0)
    }

    /// The `ssh` command with `args` (from [`OpenSsh::args`] and the like), which may ask for the
    /// passwords of `destination`; tell [`OpenSsh::done`] how it went.
    pub(crate) fn command(
        &self,
        destination: &str,
        mut args: Vec<String>,
        cancel: &AtomicBool,
        track: bool,
    ) -> Result<(Command, Option<Ticket>, Option<tempfile::NamedTempFile>), SshError> {
        let mut command = Command::new(&self.options.program);
        #[cfg(target_os = "linux")]
        let lease = crate::route::configure(self, destination, &args, &mut command, cancel, track)?;
        #[cfg(not(target_os = "linux"))]
        let lease = {
            let _ = (cancel, track);
            None
        };
        if cancel.load(Ordering::SeqCst) {
            return Err(SshError::Cancelled);
        }
        let ticket = self
            .options
            .askpass
            .as_ref()
            .and_then(|askpass| askpass.admit(destination, &mut command));
        if ticket.is_some() {
            if let Some(batch) = args.iter_mut().find(|arg| *arg == BATCH) {
                *batch = "BatchMode=no".into();
            }
            // A wrong password is not sent again. With a passphrase, being asked twice is how to
            // know that it did not open the key.
            let passphrase = self
                .options
                .askpass
                .as_ref()
                .is_some_and(|askpass| askpass.has_passphrase(destination));
            let prompts = if passphrase { 2 } else { 1 };
            command.args(["-o", &format!("NumberOfPasswordPrompts={prompts}")]);
        }
        command.args(args);
        Ok((command, ticket, lease))
    }

    /// A run of [`OpenSsh::command`] is over. Returns whether a run that may not ask had a
    /// question robotou could not answer.
    pub(crate) fn done(&self, ticket: Option<Ticket>, end: RunEnd) -> bool {
        match (&self.options.askpass, ticket) {
            (Some(askpass), Some(ticket)) => askpass.done(ticket, end),
            _ => false,
        }
    }

    /// Finishes a run and gives an unanswered noninteractive question precedence over its SSH
    /// diagnostic. A successful run did not need that answer after all.
    pub(crate) fn finish<T>(
        &self,
        ticket: Option<Ticket>,
        result: Result<T, SshError>,
    ) -> Result<T, SshError> {
        let end = match &result {
            Ok(_) => RunEnd::Succeeded,
            Err(SshError::AuthRequired(_)) => RunEnd::Refused,
            Err(_) => RunEnd::Failed,
        };
        let declined = self.done(ticket, end);
        match result {
            Err(SshError::Cancelled) => Err(SshError::Cancelled),
            Err(_) if declined => Err(unanswered_authentication()),
            other => other,
        }
    }

    /// Options every run shares: non-interactive login, timeouts and keep-alive, no
    /// forwarding; a terminal only with `tty`.
    pub(crate) fn common_args(&self, tty: bool) -> Vec<String> {
        let o = &self.options;
        let mut args: Vec<String> = Vec::new();
        if let Some(file) = &o.config_file {
            args.push("-F".into());
            args.push(file.to_string_lossy().into_owned());
        }
        args.extend([
            "-o".into(),
            BATCH.into(),
            "-o".into(),
            format!("ConnectTimeout={}", o.connect_timeout.as_secs().max(1)),
            "-o".into(),
            format!(
                "ServerAliveInterval={}",
                o.keepalive_interval.as_secs().max(1)
            ),
            "-o".into(),
            format!("ServerAliveCountMax={}", o.keepalive_count.max(1)),
            // No agent or X11 forwarding.
            "-a".into(),
            "-x".into(),
            // A terminal only for interactive sessions; commands and SFTP get none.
            if tty { "-tt" } else { "-T" }.into(),
        ]);
        args
    }
}

/// Checks that `destination` is a host alias or `user@host`, not something `ssh` would read as an
/// option or that carries spaces or control characters.
pub fn check_destination(destination: &str) -> Result<(), SshError> {
    let bad = destination.is_empty()
        || destination.starts_with('-')
        || destination
            .chars()
            .any(|c| c.is_whitespace() || c.is_control());
    if bad {
        return Err(SshError::BadDestination(destination.to_string()));
    }
    Ok(())
}

impl Transport for OpenSsh {
    fn open_ssh(&self) -> Option<&OpenSsh> {
        Some(self)
    }

    fn run(
        &self,
        destination: &str,
        remote_command: &str,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<RunOutput, SshError> {
        check_destination(destination)?;
        let (mut command, ticket, _) = self.command(
            destination,
            self.args(destination, remote_command),
            cancel,
            false,
        )?;
        let mut child = match command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                self.done(ticket, RunEnd::Failed);
                return Err(match err.kind() {
                    io::ErrorKind::NotFound => SshError::NotFound,
                    _ => SshError::Failed(err.to_string()),
                });
            }
        };
        // Both pipes are drained on their own threads so a chatty command cannot fill one and
        // stall while we wait.
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        // The time the user takes to type a code does not count.
        let asking = || match (&self.options.askpass, &ticket) {
            (Some(askpass), Some(ticket)) => askpass.waits(ticket),
            _ => false,
        };
        let status = match wait(&mut child, timeout, cancel, asking) {
            Ok(status) => status,
            Err(err) => return self.finish(ticket, Err(err)),
        };
        let stdout = stdout.join().unwrap_or_default();
        let stderr = String::from_utf8_lossy(&stderr.join().unwrap_or_default()).into_owned();
        // 255 is ssh's own failure code: the connection or login failed.
        let result = if status == Some(255) {
            Err(classify(&stderr))
        } else {
            Ok(RunOutput {
                status,
                stdout,
                stderr,
            })
        };
        self.finish(ticket, result)
    }
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut out);
        }
        out
    })
}

/// Waits for `child`, killing it when `timeout` passes or `cancel` is set.
pub(crate) fn wait(
    child: &mut Child,
    timeout: Duration,
    cancel: &AtomicBool,
    asking: impl Fn() -> bool,
) -> Result<Option<i32>, SshError> {
    let mut left = timeout;
    let mut last = Instant::now();
    loop {
        let now = Instant::now();
        if !asking() {
            left = left.saturating_sub(now - last);
        }
        last = now;
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code()),
            Ok(None) => {}
            Err(err) => return Err(SshError::Failed(err.to_string())),
        }
        let stop = if cancel.load(Ordering::SeqCst) {
            Some(SshError::Cancelled)
        } else if left.is_zero() {
            Some(SshError::TimedOut)
        } else {
            None
        };
        if let Some(err) = stop {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Sorts an `ssh` failure by its message. Unknown messages are [`SshError::Failed`].
pub fn classify(stderr: &str) -> SshError {
    let text = stderr.trim();
    let line = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("remote host identification has changed")
        || (lower.contains("host key for") && lower.contains("has changed"))
    {
        SshError::HostKeyChanged(line)
    } else if lower.contains("host key verification failed")
        || lower.contains("no matching host key")
    {
        SshError::HostKeyUnknown(line)
    } else if lower.contains("permission denied")
        || lower.contains("too many authentication failures")
        || lower.contains("no supported authentication methods")
    {
        SshError::AuthRequired(line)
    } else if lower.contains("robotou-route-unreachable") {
        SshError::Unreachable(t!("No selected SSH interface could reach the host"))
    } else if lower.contains("could not resolve hostname")
        || lower.contains("name or service not known")
        || lower.contains("connection timed out")
        || lower.contains("operation timed out")
        || lower.contains("connection refused")
        || lower.contains("no route to host")
        || lower.contains("address family not supported")
        || lower.contains("cannot assign requested address")
        || lower.contains("network is unreachable")
        || lower.contains("connection reset")
        || lower.contains("connection closed")
        || lower.contains("broken pipe")
    {
        SshError::Unreachable(line)
    } else if line.is_empty() {
        SshError::Failed(t!("ssh exited with status 255"))
    } else {
        SshError::Failed(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_are_non_interactive_and_keep_host_key_checking() {
        let args = OpenSsh::default().args("deb@dev", "uname -s");
        let joined = args.join(" ");
        assert!(joined.contains("BatchMode=yes"));
        assert!(joined.contains("ConnectTimeout=10"));
        assert!(joined.contains("ServerAliveInterval=15"));
        assert!(joined.contains("ServerAliveCountMax=3"));
        assert!(!joined
            .to_ascii_lowercase()
            .contains("stricthostkeychecking"));
        assert!(args.contains(&"-a".to_string()), "no agent forwarding");
        // The destination comes after `--`, and the command is one argument.
        assert_eq!(args[args.len() - 3..], ["--", "deb@dev", "uname -s"]);
        assert!(
            !args.contains(&"-F".to_string()),
            "the user's own config by default"
        );

        let own = OpenSsh::new(SshOptions {
            config_file: Some(PathBuf::from("/tmp/fixture/ssh_config")),
            ..SshOptions::default()
        });
        let args = own.args("alpha", "true");
        assert_eq!(args[..2], ["-F", "/tmp/fixture/ssh_config"]);

        let sftp = OpenSsh::default().sftp_args("deb@dev");
        assert!(sftp.join(" ").contains("BatchMode=yes"));
        assert_eq!(sftp[sftp.len() - 4..], ["-s", "--", "deb@dev", "sftp"]);
        assert!(OpenSsh::default().sftp_command("-oProxyCommand=x").is_err());

        let term = OpenSsh::default().terminal_args("deb@dev", "tmux new-session -A -s r");
        assert!(term.contains(&"-tt".to_string()) && !term.contains(&"-T".to_string()));
        assert!(term.join(" ").contains("BatchMode=yes"));
        assert!(term.contains(&"-a".to_string()), "no agent forwarding");
        assert_eq!(
            term[term.len() - 3..],
            ["--", "deb@dev", "tmux new-session -A -s r"]
        );
    }

    #[test]
    fn destinations_that_look_like_options_are_refused() {
        assert!(check_destination("deb@dev").is_ok());
        assert!(check_destination("dev-box").is_ok());
        for bad in ["", "-oProxyCommand=evil", "a b", "host\n"] {
            assert!(check_destination(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn failures_are_sorted_by_kind() {
        let cases = [
            (
                "@@@@\n@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n@@@@\nHost key verification failed.",
                "changed",
            ),
            ("No ED25519 host key is known for dev and you have requested strict checking.\r\nHost key verification failed.\r\n", "unknown"),
            ("deb@dev: Permission denied (publickey,password).", "auth"),
            ("ssh: Could not resolve hostname nope.invalid: Name or service not known", "unreachable"),
            ("ssh: connect to host 10.0.0.9 port 22: Connection timed out", "unreachable"),
            ("ssh: connect to host dev port 22: Connection refused", "unreachable"),
            ("kex_exchange_identification: something odd", "failed"),
            ("", "failed"),
        ];
        for (stderr, want) in cases {
            let got = match classify(stderr) {
                SshError::HostKeyChanged(_) => "changed",
                SshError::HostKeyUnknown(_) => "unknown",
                SshError::AuthRequired(_) => "auth",
                SshError::Unreachable(_) => "unreachable",
                SshError::Failed(_) => "failed",
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!(got, want, "for {stderr:?}");
        }
        assert!(SshError::Unreachable(String::new()).is_transient());
        assert!(!SshError::HostKeyChanged(String::new()).is_transient());
        assert!(!SshError::AuthRequired(String::new()).is_transient());
    }

    #[cfg(unix)]
    #[test]
    fn the_time_the_user_takes_does_not_count() {
        let waited = |asking: bool| {
            let mut child = Command::new("sleep").arg("0.5").spawn().unwrap();
            let timeout = Duration::from_millis(100);
            wait(&mut child, timeout, &AtomicBool::new(false), || asking)
        };
        assert_eq!(waited(true), Ok(Some(0)));
        assert_eq!(waited(false), Err(SshError::TimedOut));
    }

    #[test]
    fn a_missing_ssh_program_is_reported() {
        let ssh = OpenSsh::new(SshOptions {
            program: PathBuf::from("robotou-no-such-ssh-program"),
            ..SshOptions::default()
        });
        let err = ssh
            .run(
                "dev",
                "true",
                Duration::from_secs(5),
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert_eq!(err, SshError::NotFound);
    }
}

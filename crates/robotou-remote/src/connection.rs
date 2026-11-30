//! One logical connection to a host: connect (log in and probe), cancel, disconnect, and the
//! state that results. Each attempt runs on its own worker thread and is numbered; a result from
//! an attempt that was cancelled or replaced is dropped, so a late answer never changes a newer
//! state. Reconnecting with backoff builds on this (M7.1).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::probe::{self, Capabilities};
use crate::ssh::{check_destination, SshError, Transport};

/// Where a connection stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    /// Not connected, and not trying.
    Disconnected,
    /// Logging in and probing.
    Connecting,
    /// Logged in; the probe's findings.
    Connected(Capabilities),
    /// The login needs the user: an unknown or changed host key, or credentials that
    /// non-interactive mode cannot use. Not retried automatically.
    AuthRequired(SshError),
    /// The host could not be reached; trying again later may work.
    Unreachable(SshError),
    /// Failed for a reason retrying will not fix.
    Failed(SshError),
}

impl ConnectionState {
    /// A short label for the status line.
    pub fn label(&self) -> String {
        match self {
            ConnectionState::Disconnected => "disconnected".into(),
            ConnectionState::Connecting => "connecting…".into(),
            ConnectionState::Connected(caps) => format!("connected · {}", caps.summary()),
            ConnectionState::AuthRequired(err) => format!("action needed: {err}"),
            ConnectionState::Unreachable(err) => format!("unreachable: {err}"),
            ConnectionState::Failed(err) => format!("failed: {err}"),
        }
    }
}

/// How long one login-and-probe attempt may take before it is stopped.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);

type Outcome = (u64, Result<Capabilities, SshError>);

/// A connection to one `ssh` destination.
pub struct Connection {
    destination: String,
    transport: Arc<dyn Transport>,
    state: ConnectionState,
    /// Number of the current attempt; results of other attempts are dropped.
    attempt: u64,
    /// Stops the current attempt's `ssh`.
    cancel: Option<Arc<AtomicBool>>,
    results_tx: Sender<Outcome>,
    results: Receiver<Outcome>,
}

impl Connection {
    /// A disconnected connection to `destination` (an SSH config alias or `user@host`).
    pub fn new(destination: &str, transport: Arc<dyn Transport>) -> Connection {
        let (results_tx, results) = channel();
        Connection {
            destination: destination.to_string(),
            transport,
            state: ConnectionState::Disconnected,
            attempt: 0,
            cancel: None,
            results_tx,
            results,
        }
    }

    /// The destination this connection logs in to.
    pub fn destination(&self) -> &str {
        &self.destination
    }

    /// The current state.
    pub fn state(&self) -> &ConnectionState {
        &self.state
    }

    /// Starts logging in and probing. Does nothing while an attempt is running; any earlier
    /// result is replaced.
    pub fn connect(&mut self) {
        if self.state == ConnectionState::Connecting {
            return;
        }
        if let Err(err) = check_destination(&self.destination) {
            self.state = ConnectionState::Failed(err);
            return;
        }
        self.attempt += 1;
        let attempt = self.attempt;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(Arc::clone(&cancel));
        self.state = ConnectionState::Connecting;
        let transport = Arc::clone(&self.transport);
        let destination = self.destination.clone();
        let results = self.results_tx.clone();
        thread::spawn(move || {
            let result = probe::run(transport.as_ref(), &destination, ATTEMPT_TIMEOUT, &cancel);
            let _ = results.send((attempt, result));
        });
    }

    /// Stops any attempt and forgets the connection. A result still on its way is dropped.
    pub fn disconnect(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::SeqCst);
        }
        self.attempt += 1;
        self.state = ConnectionState::Disconnected;
    }

    /// Applies results that have arrived. Returns true when the state changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok((attempt, result)) = self.results.try_recv() {
            if attempt != self.attempt {
                continue;
            }
            self.cancel = None;
            self.state = match result {
                Ok(caps) => ConnectionState::Connected(caps),
                Err(
                    err @ (SshError::HostKeyUnknown(_)
                    | SshError::HostKeyChanged(_)
                    | SshError::AuthRequired(_)),
                ) => ConnectionState::AuthRequired(err),
                Err(err) if err.is_transient() => ConnectionState::Unreachable(err),
                Err(err) => ConnectionState::Failed(err),
            };
            changed = true;
        }
        changed
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::RunOutput;
    use std::sync::Mutex;
    use std::time::Instant;

    const REPORT: &str = "robotou-probe-begin\nos=Linux\narch=x86_64\nhome=/home/deb\nshell=/bin/bash\ntmux=tmux 3.5a\ngit=/usr/bin/git\nrobotou-probe-end\n";

    /// Answers each run with the next scripted result; a run with `hold` waits until it is
    /// released or cancelled.
    struct Fake {
        answers: Mutex<Vec<Result<RunOutput, SshError>>>,
        hold: Mutex<Option<Receiver<()>>>,
        runs: Mutex<Vec<(String, String)>>,
    }

    impl Fake {
        fn new(answers: Vec<Result<RunOutput, SshError>>) -> Arc<Fake> {
            Arc::new(Fake {
                answers: Mutex::new(answers),
                hold: Mutex::new(None),
                runs: Mutex::new(Vec::new()),
            })
        }
    }

    impl Transport for Fake {
        fn run(
            &self,
            destination: &str,
            remote_command: &str,
            _timeout: Duration,
            cancel: &AtomicBool,
        ) -> Result<RunOutput, SshError> {
            self.runs
                .lock()
                .unwrap()
                .push((destination.into(), remote_command.into()));
            let hold = self.hold.lock().unwrap().take();
            if let Some(release) = hold {
                loop {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(SshError::Cancelled);
                    }
                    if release.try_recv().is_ok() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            }
            self.answers.lock().unwrap().remove(0)
        }
    }

    fn ok(stdout: &str) -> Result<RunOutput, SshError> {
        Ok(RunOutput {
            status: Some(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: String::new(),
        })
    }

    fn settle(conn: &mut Connection) {
        let start = Instant::now();
        while conn.state() == &ConnectionState::Connecting {
            assert!(start.elapsed() < Duration::from_secs(10), "no result");
            conn.poll();
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn connect_probes_the_host_and_reports_its_capabilities() {
        let fake = Fake::new(vec![ok(REPORT)]);
        let mut conn = Connection::new("deb@dev", fake.clone());
        assert_eq!(conn.state(), &ConnectionState::Disconnected);
        conn.connect();
        assert_eq!(conn.state(), &ConnectionState::Connecting);
        settle(&mut conn);
        let ConnectionState::Connected(caps) = conn.state() else {
            panic!("{:?}", conn.state());
        };
        assert_eq!(caps.os, "Linux");
        assert_eq!(
            conn.state().label(),
            "connected · Linux x86_64 · tmux 3.5a · git"
        );
        let runs = fake.runs.lock().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].0, "deb@dev");
        assert!(runs[0].1.starts_with("sh -c '"), "the probe runs under sh");
    }

    #[test]
    fn failures_map_to_states_that_say_what_to_do() {
        let cases = [
            (Err(SshError::HostKeyChanged("changed".into())), "auth"),
            (Err(SshError::HostKeyUnknown("unknown".into())), "auth"),
            (Err(SshError::AuthRequired("denied".into())), "auth"),
            (
                Err(SshError::Unreachable("timed out".into())),
                "unreachable",
            ),
            (Err(SshError::TimedOut), "unreachable"),
            (Err(SshError::NotFound), "failed"),
            (ok("no markers here"), "failed"),
        ];
        for (answer, want) in cases {
            let mut conn = Connection::new("dev", Fake::new(vec![answer]));
            conn.connect();
            settle(&mut conn);
            let got = match conn.state() {
                ConnectionState::AuthRequired(_) => "auth",
                ConnectionState::Unreachable(_) => "unreachable",
                ConnectionState::Failed(_) => "failed",
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!(got, want);
        }
    }

    #[test]
    fn a_bad_destination_fails_without_running_ssh() {
        let fake = Fake::new(Vec::new());
        let mut conn = Connection::new("-oProxyCommand=evil", fake.clone());
        conn.connect();
        assert!(matches!(
            conn.state(),
            ConnectionState::Failed(SshError::BadDestination(_))
        ));
        assert!(fake.runs.lock().unwrap().is_empty());
    }

    #[test]
    fn disconnect_cancels_the_attempt_and_drops_its_late_result() {
        let (release, hold) = channel();
        let fake = Fake::new(vec![ok(REPORT), ok(REPORT)]);
        *fake.hold.lock().unwrap() = Some(hold);
        let mut conn = Connection::new("dev", fake.clone());
        conn.connect();
        // A second connect while the first runs starts nothing new.
        conn.connect();
        conn.disconnect();
        assert_eq!(conn.state(), &ConnectionState::Disconnected);
        let _ = release.send(());
        // The cancelled attempt reports `Cancelled`; it belongs to an old attempt and is dropped.
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(200) {
            assert!(!conn.poll(), "a stale result changed the state");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(conn.state(), &ConnectionState::Disconnected);
        assert_eq!(
            fake.runs.lock().unwrap().len(),
            1,
            "one worker per connection"
        );

        // Connecting again works and uses a fresh attempt.
        conn.connect();
        settle(&mut conn);
        assert!(matches!(conn.state(), ConnectionState::Connected(_)));
    }
}

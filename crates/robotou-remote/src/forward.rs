//! Local port forwarding (M7.5): a port on this machine that reaches a port on (or near) the host,
//! through `ssh -N -L`, or (M8-5f) through the host's robotou server on the connection the
//! workspace uses: robotou listens here and each connection becomes a channel there. The local end is always bound to the loopback address, never to every
//! interface, so nothing on the network can use the tunnel.
//!
//! Each forward is one `ssh` process. It is started only when the local port is free (another
//! program using it is reported, not fought over), and with `ExitOnForwardFailure`, so a refused
//! forward ends at once instead of running uselessly. When the process ends because the
//! connection was lost it is started again after a wait (1 s, doubling to 30 s), one process at a
//! time; when the forward itself was refused it stops and says why.

use std::io::Read;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use robotou_core::t;

use crate::connection::Backoff;
use crate::ssh::{check_destination, OpenSsh};

/// The loopback address every forward listens on.
pub const LOOPBACK: &str = "127.0.0.1";

/// How long a forward's `ssh` must stay up to count as working.
const SETTLE: Duration = Duration::from_secs(1);

/// One forwarding rule: local port → `host:remote` as the SSH host sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardRule {
    pub local: u16,
    /// Where the host connects to: `localhost` (the host itself) unless given.
    pub host: String,
    pub remote: u16,
}

impl ForwardRule {
    /// Reads `8080` (the same port on the host), `8080:3000` (local 8080 to the host's 3000) or
    /// `8080:db:5432` (local 8080 to `db:5432` as the host reaches it).
    pub fn parse(text: &str) -> Result<ForwardRule, String> {
        let text = text.trim();
        let port = |p: &str| {
            p.parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| t!("not a port: {port}", port = format!("{p:?}")))
        };
        let parts: Vec<&str> = text.split(':').collect();
        let rule = match parts.as_slice() {
            [p] => ForwardRule {
                local: port(p)?,
                host: "localhost".into(),
                remote: port(p)?,
            },
            [l, r] => ForwardRule {
                local: port(l)?,
                host: "localhost".into(),
                remote: port(r)?,
            },
            [l, h, r] => ForwardRule {
                local: port(l)?,
                host: h.to_string(),
                remote: port(r)?,
            },
            _ => {
                return Err(t!(
                    "not a forward: {text} (use 8080, 8080:3000 or 8080:db:5432)",
                    text = format!("{text:?}")
                ))
            }
        };
        let host_ok = !rule.host.is_empty()
            && rule
                .host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        if !host_ok {
            return Err(t!(
                "not a host name: {host}",
                host = format!("{:?}", rule.host)
            ));
        }
        Ok(rule)
    }

    /// `127.0.0.1:8080 → localhost:3000`.
    pub fn label(&self) -> String {
        format!("{LOOPBACK}:{} → {}:{}", self.local, self.host, self.remote)
    }

    /// The `-L` value: loopback first, always.
    fn spec(&self) -> String {
        format!("{LOOPBACK}:{}:{}:{}", self.local, self.host, self.remote)
    }
}

impl OpenSsh {
    /// The arguments of a forward to `destination`: no command (`-N`), no terminal, and an exit
    /// as soon as the forward cannot be set up.
    pub fn forward_args(&self, destination: &str, rule: &ForwardRule) -> Vec<String> {
        let mut args = self.common_args(false);
        args.extend([
            "-N".into(),
            "-o".into(),
            "ExitOnForwardFailure=yes".into(),
            "-L".into(),
            rule.spec(),
            "--".into(),
            destination.into(),
        ]);
        args
    }
}

/// Whether nothing on this machine listens on the loopback port `port`.
pub fn local_port_free(port: u16) -> bool {
    TcpListener::bind((LOOPBACK, port)).is_ok()
}

/// Where a forward stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardState {
    /// Its `ssh` was just started.
    Starting,
    /// Its `ssh` has stayed up: the port works.
    Up,
    /// The connection was lost; it starts again at this time.
    Waiting(Instant),
    /// It will not start again by itself, for this reason.
    Stopped(String),
}

impl ForwardState {
    pub fn label(&self, now: Instant) -> String {
        match self {
            ForwardState::Starting => t!("starting"),
            ForwardState::Up => t!("up"),
            ForwardState::Waiting(at) => t!(
                "reconnecting in {seconds}s",
                seconds = at.saturating_duration_since(now).as_secs() + 1
            ),
            ForwardState::Stopped(why) => t!("stopped: {why}", why),
        }
    }
}

/// One forward and its `ssh` process (or its listener, through the host's server).
pub struct Forward {
    pub rule: ForwardRule,
    destination: String,
    ssh: OpenSsh,
    child: Option<Child>,
    tunnel: Option<Tunnel>,
    stderr: Arc<Mutex<String>>,
    state: ForwardState,
    started: Instant,
    failures: u32,
    backoff: Backoff,
}

impl Forward {
    /// Starts forwarding `rule` to `destination`, unless the local port is taken.
    pub fn start(ssh: OpenSsh, destination: &str, rule: ForwardRule) -> Result<Forward, String> {
        check_destination(destination).map_err(|e| e.to_string())?;
        if !local_port_free(rule.local) {
            return Err(t!(
                "{address} is already in use on this machine",
                address = format!("{LOOPBACK}:{}", rule.local)
            ));
        }
        let mut forward = Forward {
            rule,
            destination: destination.to_string(),
            ssh,
            child: None,
            tunnel: None,
            stderr: Arc::new(Mutex::new(String::new())),
            state: ForwardState::Starting,
            started: Instant::now(),
            failures: 0,
            backoff: Backoff::default(),
        };
        forward.spawn()?;
        Ok(forward)
    }

    /// Forwards `rule` through the host's robotou server on `link`, unless the local port is
    /// taken. It is up at once and stays up: a connection lost meanwhile is made again by the
    /// next connection to the port.
    pub fn through_server(
        link: Arc<crate::HostLink>,
        rule: ForwardRule,
    ) -> Result<Forward, String> {
        let listener = TcpListener::bind((LOOPBACK, rule.local)).map_err(|_| {
            t!(
                "{address} is already in use on this machine",
                address = format!("{LOOPBACK}:{}", rule.local)
            )
        })?;
        let tunnel = Tunnel::start(listener, link, rule.host.clone(), rule.remote)
            .map_err(|e| e.to_string())?;
        Ok(Forward {
            rule,
            destination: String::new(),
            ssh: OpenSsh::default(),
            child: None,
            tunnel: Some(tunnel),
            stderr: Arc::new(Mutex::new(String::new())),
            state: ForwardState::Up,
            started: Instant::now(),
            failures: 0,
            backoff: Backoff::default(),
        })
    }

    /// What went wrong with the last connection through the server, if anything.
    pub fn last_error(&self) -> Option<String> {
        self.tunnel.as_ref().and_then(Tunnel::last_error)
    }

    /// The same, with other retry delays (tests).
    pub fn with_backoff(mut self, backoff: Backoff) -> Forward {
        self.backoff = backoff;
        self
    }

    pub fn state(&self) -> &ForwardState {
        &self.state
    }

    fn spawn(&mut self) -> Result<(), String> {
        let mut child = Command::new(&self.ssh.options.program)
            .args(self.ssh.forward_args(&self.destination, &self.rule))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| t!("cannot start ssh: {e}", e))?;
        let buffer = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let buffer = Arc::clone(&buffer);
            thread::spawn(move || {
                let mut chunk = [0u8; 1024];
                while let Ok(n) = stderr.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    let mut text = buffer.lock().unwrap_or_else(|e| e.into_inner());
                    text.push_str(&String::from_utf8_lossy(&chunk[..n]));
                    let keep = text.len().saturating_sub(4096);
                    text.drain(..keep);
                }
            });
        }
        self.stderr = buffer;
        self.child = Some(child);
        self.started = Instant::now();
        self.state = ForwardState::Starting;
        Ok(())
    }

    /// Looks at the process at `now`: marks it up once it has stayed up, and starts it again
    /// when the connection was lost and the wait is over. Returns true when the state changed.
    pub fn poll(&mut self, now: Instant) -> bool {
        let before = self.state.clone();
        if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(None) => {
                    if self.state == ForwardState::Starting && now >= self.started + SETTLE {
                        self.state = ForwardState::Up;
                        self.failures = 0;
                    }
                }
                Ok(Some(status)) => {
                    self.child = None;
                    // Give the stderr reader a moment to take the last words.
                    thread::sleep(Duration::from_millis(20));
                    let stderr = self.stderr.lock().map(|s| s.clone()).unwrap_or_default();
                    self.ended(status.code(), &stderr, now);
                }
                Err(e) => {
                    self.child = None;
                    self.state = ForwardState::Stopped(e.to_string());
                }
            }
        }
        let due = matches!(self.state, ForwardState::Waiting(at) if now >= at);
        if due && self.respawn().is_err() {
            self.failures += 1;
            self.wait_or_give_up(now);
        }
        self.state != before
    }

    fn respawn(&mut self) -> Result<(), String> {
        if !local_port_free(self.rule.local) {
            self.state = ForwardState::Stopped(t!(
                "{address} was taken by another program meanwhile",
                address = format!("{LOOPBACK}:{}", self.rule.local)
            ));
            return Ok(());
        }
        self.spawn()
    }

    /// The process ended with `code`; `stderr` says why.
    fn ended(&mut self, code: Option<i32>, stderr: &str, now: Instant) {
        let lower = stderr.to_ascii_lowercase();
        let refused = lower.contains("address already in use")
            || lower.contains("cannot listen")
            || lower.contains("forwarding failed")
            || lower.contains("administratively prohibited")
            || lower.contains("permission denied")
            || lower.contains("host key");
        // 255 is ssh's own failure (a dropped link among them). No code means a signal killed
        // it, which robotou never does while the forward should run (`stop` ends it first), so a
        // new connection is tried as well.
        let lost = matches!(code, None | Some(255));
        if refused || !lost {
            let last = stderr
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("ssh ended")
                .trim()
                .to_string();
            self.state = ForwardState::Stopped(last);
            return;
        }
        // The connection was lost: start again after a wait that grows while it keeps failing.
        if now.duration_since(self.started) >= Duration::from_secs(5) {
            self.failures = 0;
        }
        self.failures += 1;
        self.wait_or_give_up(now);
    }

    /// Waits before the next try, or after [`robotou_core::RECONNECT_TRIES`] failed tries in a
    /// row, stops.
    fn wait_or_give_up(&mut self, now: Instant) {
        if self.failures > robotou_core::RECONNECT_TRIES {
            self.state = ForwardState::Stopped(t!(
                "connection lost; gave up after {tries} tries (`remote forward` starts it again)",
                tries = robotou_core::RECONNECT_TRIES
            ));
            return;
        }
        let delay = self.backoff.delay(self.failures, 0.5);
        self.state = ForwardState::Waiting(now + delay);
    }

    /// Stops the forward.
    pub fn stop(&mut self) {
        if let Some(tunnel) = self.tunnel.take() {
            tunnel.stop();
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.state = ForwardState::Stopped("stopped".into());
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The listener of a forward through the host's server, and its accepting thread.
struct Tunnel {
    stop: Arc<std::sync::atomic::AtomicBool>,
    port: u16,
    last_error: Arc<Mutex<Option<String>>>,
}

impl Tunnel {
    fn start(
        listener: TcpListener,
        link: Arc<crate::HostLink>,
        host: String,
        port: u16,
    ) -> std::io::Result<Tunnel> {
        let local = listener.local_addr()?.port();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let last_error = Arc::new(Mutex::new(None));
        {
            let (stop, last_error) = (Arc::clone(&stop), Arc::clone(&last_error));
            thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    let Ok(stream) = stream else { continue };
                    let (link, host, last_error) =
                        (Arc::clone(&link), host.clone(), Arc::clone(&last_error));
                    thread::spawn(move || {
                        if let Err(e) = carry(stream, &link, &host, port) {
                            *last_error.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(e.to_string());
                        }
                    });
                }
            });
        }
        Ok(Tunnel {
            stop,
            port: local,
            last_error,
        })
    }

    fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Stops listening (connections already carried finish by themselves).
    fn stop(self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // Wakes the accepting thread, which then sees `stop`.
        let _ = std::net::TcpStream::connect((LOOPBACK, self.port));
    }
}

/// Carries one connection to the port through the server, both ways, until both have ended.
fn carry(
    stream: std::net::TcpStream,
    link: &crate::HostLink,
    host: &str,
    port: u16,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let channel = match link.with(|c| c.tcp(host, port)) {
        Ok(channel) => channel,
        Err(e) => {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return Err(e);
        }
    };
    let _ = stream.set_nodelay(true);
    let mut reader = stream.try_clone()?;
    let sender = channel.clone();
    let up = thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sender.send(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = sender.close();
    });
    let mut writer = stream;
    let mut writable = true;
    while let Ok(Some(robotou_server::ChannelEvent::Data(bytes))) = channel.recv() {
        // Once this side is gone the rest is read and dropped, so the host is not held.
        if writable && writer.write_all(&bytes).is_err() {
            writable = false;
        }
    }
    let _ = writer.shutdown(std::net::Shutdown::Write);
    let _ = up.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests that bind ports or start processes run one at a time: a process started by one
    /// test inherits, between fork and exec, whatever another has open at that moment (a
    /// listening port it is about to free, a script it is still writing), which made them fail
    /// now and then with "already in use" or "Text file busy".
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn rules_parse_and_bad_ones_are_refused() {
        assert_eq!(
            ForwardRule::parse("8080").unwrap(),
            ForwardRule {
                local: 8080,
                host: "localhost".into(),
                remote: 8080
            }
        );
        assert_eq!(ForwardRule::parse("8080:3000").unwrap().remote, 3000);
        let db = ForwardRule::parse("15432:db.internal:5432").unwrap();
        assert_eq!(db.host, "db.internal");
        assert_eq!(db.label(), "127.0.0.1:15432 → db.internal:5432");
        for bad in [
            "",
            "0",
            "70000",
            "a",
            "1:2:3:4",
            "8080:-oProxy=x:22",
            "8080:a b:22",
        ] {
            assert!(ForwardRule::parse(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn a_forward_listens_on_loopback_only_and_stops_when_refused() {
        let rule = ForwardRule::parse("8080:3000").unwrap();
        let args = OpenSsh::default().forward_args("deb@dev", &rule);
        assert!(args.contains(&"127.0.0.1:8080:localhost:3000".to_string()));
        assert!(args.contains(&"ExitOnForwardFailure=yes".to_string()));
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(args.contains(&"-N".to_string()) && args.contains(&"-a".to_string()));
        assert!(!args
            .iter()
            .any(|a| a.starts_with("0.0.0.0") || a.starts_with("*:")));
        assert_eq!(args[args.len() - 2..], ["--", "deb@dev"]);
    }

    #[test]
    fn a_port_in_use_is_reported_not_taken() {
        let _serial = serial();
        let held = TcpListener::bind((LOOPBACK, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        assert!(!local_port_free(port));
        let rule = ForwardRule::parse(&port.to_string()).unwrap();
        let err = Forward::start(OpenSsh::default(), "dev", rule)
            .err()
            .unwrap();
        assert!(err.contains("already in use"), "{err}");
        drop(held);
        assert!(local_port_free(port));
    }

    /// A stand-in for `ssh` that runs `script` with `sh`, ignoring its arguments.
    #[cfg(unix)]
    fn fake_ssh(script: &str) -> OpenSsh {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("robotou-forward-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ssh");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        OpenSsh::new(crate::ssh::SshOptions {
            program: path,
            ..crate::ssh::SshOptions::default()
        })
    }

    #[cfg(unix)]
    fn free_port() -> u16 {
        TcpListener::bind((LOOPBACK, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[cfg(unix)]
    fn poll_until(forward: &mut Forward, what: &str, done: impl Fn(&ForwardState) -> bool) {
        let start = Instant::now();
        while !done(forward.state()) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{what}: {:?}",
                forward.state()
            );
            forward.poll(Instant::now());
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_forward_that_stays_up_is_up_and_a_lost_one_comes_back() {
        let _serial = serial();
        let marker =
            std::env::temp_dir().join(format!("robotou-forward-runs-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        // Lost the first time (255, connection reset), up the second.
        let ssh = fake_ssh(&format!(
            "echo run >> '{m}'; if [ $(wc -l < '{m}') -lt 2 ]; then echo 'Connection reset by peer' >&2; exit 255; fi; exec sleep 30",
            m = marker.display()
        ));
        let rule = ForwardRule::parse(&free_port().to_string()).unwrap();
        let fast = Backoff {
            initial: Duration::from_millis(50),
            ..Backoff::default()
        };
        let mut forward = Forward::start(ssh, "dev", rule).unwrap().with_backoff(fast);
        poll_until(&mut forward, "never came back up", |s| {
            *s == ForwardState::Up
        });
        let runs = std::fs::read_to_string(&marker).unwrap().lines().count();
        assert_eq!(runs, 2, "one restart after the loss, never two at once");
        forward.stop();
        let _ = std::fs::remove_file(&marker);
    }

    #[cfg(unix)]
    #[test]
    fn a_forward_that_keeps_losing_its_connection_stops_after_three_tries() {
        let _serial = serial();
        let marker =
            std::env::temp_dir().join(format!("robotou-forward-gone-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let ssh = fake_ssh(&format!(
            "echo run >> '{m}'; echo 'Connection reset by peer' >&2; exit 255",
            m = marker.display()
        ));
        let rule = ForwardRule::parse(&free_port().to_string()).unwrap();
        let fast = Backoff {
            initial: Duration::from_millis(20),
            max: Duration::from_millis(50),
            ..Backoff::default()
        };
        let mut forward = Forward::start(ssh, "dev", rule).unwrap().with_backoff(fast);
        poll_until(
            &mut forward,
            "never gave up",
            |s| matches!(s, ForwardState::Stopped(why) if why.contains("gave up after 3 tries")),
        );
        let runs = std::fs::read_to_string(&marker).unwrap().lines().count();
        assert_eq!(runs, 1 + robotou_core::RECONNECT_TRIES as usize);
        let _ = std::fs::remove_file(&marker);
    }

    #[cfg(unix)]
    #[test]
    fn a_killed_ssh_counts_as_a_lost_connection() {
        let _serial = serial();
        let marker =
            std::env::temp_dir().join(format!("robotou-forward-killed-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let ssh = fake_ssh(&format!(
            "echo run >> '{m}'; if [ $(wc -l < '{m}') -lt 2 ]; then kill -9 $$; fi; exec sleep 30",
            m = marker.display()
        ));
        let rule = ForwardRule::parse(&free_port().to_string()).unwrap();
        let fast = Backoff {
            initial: Duration::from_millis(50),
            ..Backoff::default()
        };
        let mut forward = Forward::start(ssh, "dev", rule).unwrap().with_backoff(fast);
        poll_until(&mut forward, "never came back up", |s| {
            *s == ForwardState::Up
        });
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 2);
        forward.stop();
        let _ = std::fs::remove_file(&marker);
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_forward_stops_and_says_why() {
        let _serial = serial();
        let ssh = fake_ssh(
            "echo 'bind [127.0.0.1]:8080: Address already in use' >&2; echo 'channel_setup_fwd_listener_tcpip: cannot listen to port: 8080' >&2; exit 255",
        );
        let rule = ForwardRule::parse(&free_port().to_string()).unwrap();
        let mut forward = Forward::start(ssh, "dev", rule).unwrap();
        poll_until(&mut forward, "never stopped", |s| {
            matches!(s, ForwardState::Stopped(_))
        });
        let ForwardState::Stopped(why) = forward.state().clone() else {
            unreachable!()
        };
        assert!(why.contains("cannot listen"), "{why}");
    }
}

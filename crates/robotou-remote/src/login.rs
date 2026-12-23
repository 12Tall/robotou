//! Probing a host and connecting to its robotou server in one login. A host that asks
//! for a one-time code asks again at every login, and a code is often good once, so the probe and
//! `server stdio` must not each log in. One `ssh -T` runs the probe, which prints its report
//! between the markers and then, when it found a server, becomes `server stdio` on the same
//! standard input and output (see [`crate::probe::serving_command`]). This reads the report
//! line by line and hands the same buffered reader on to the protocol, so what the server sent
//! right after the end marker is not lost.
//!
//! A host that does not run the POSIX probe (Windows, whose `cmd` has other lines) comes back as
//! [`SshError::Failed`], as with [`crate::probe::run`]: the caller asks it as Windows and links in
//! a second login, since `cmd` cannot hand its input and output to the server as `exec` does.

use std::io::{self, BufRead, BufReader, Read};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use robotou_core::t;
use robotou_server::Client;

use crate::askpass::RunEnd;
use crate::probe::{self, Capabilities, SshRoute};
use crate::server_files::Link;
use crate::ssh::{check_destination, classify, wait, OpenSsh, SshError};

/// What one login found.
pub struct Found {
    pub caps: Capabilities,
    /// `None` when the host has no robotou server; else the connection to it, or why that failed
    /// (an old server, a robotou from before `server stdio`).
    pub server: Option<io::Result<Link>>,
}

/// The most the probe's report, with whatever a login script printed before it, may take.
const REPORT_LIMIT: u64 = 256 * 1024;

/// The most of `ssh`'s messages that is kept.
const STDERR_LIMIT: usize = 64 * 1024;

/// Reads the probe's report from `reader` up to its end marker and not a byte further: what
/// comes after belongs to the server's protocol, which is read from the same `reader`.
pub fn read_report(reader: &mut impl BufRead) -> Result<Capabilities, String> {
    let mut text = String::new();
    let mut begun = false;
    let mut left = REPORT_LIMIT;
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take(left)
            .read_until(b'\n', &mut line)
            .map_err(|e| e.to_string())?;
        left -= read as u64;
        // The end of the output, or of what a report may take, before the end marker.
        if read == 0 || !line.ends_with(b"\n") {
            return probe::parse(&text);
        }
        let this = String::from_utf8_lossy(&line);
        let trimmed = this.trim_end();
        begun = begun || trimmed == probe::BEGIN;
        text.push_str(&this);
        if begun && trimmed == probe::END {
            return probe::parse(&text);
        }
    }
}

/// What the reading thread tells.
enum Step {
    Report(Result<Box<Capabilities>, String>),
    Linked(io::Result<Client>),
}

/// The time an attempt has left; the time the user takes to answer a question does not count.
struct Budget<'a> {
    left: Duration,
    last: Instant,
    asking: &'a dyn Fn() -> bool,
}

impl Budget<'_> {
    fn tick(&mut self) {
        let now = Instant::now();
        if !(self.asking)() {
            self.left = self.left.saturating_sub(now - self.last);
        }
        self.last = now;
    }
}

/// The next thing the reading thread tells; stops `child` when the time is out or `cancel` is set.
fn next(
    steps: &Receiver<Step>,
    child: &mut Child,
    budget: &mut Budget,
    cancel: &AtomicBool,
) -> Result<Step, SshError> {
    loop {
        match steps.recv_timeout(Duration::from_millis(20)) {
            Ok(step) => return Ok(step),
            Err(RecvTimeoutError::Disconnected) => {
                stop(child);
                return Err(SshError::Failed(t!(
                    "the probe's report was cut off (no end marker)"
                )));
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        budget.tick();
        let err = if cancel.load(Ordering::SeqCst) {
            SshError::Cancelled
        } else if budget.left.is_zero() {
            SshError::TimedOut
        } else {
            continue;
        };
        stop(child);
        return Err(err);
    }
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Keeps the last `STDERR_LIMIT` bytes of what `pipe` says and goes on reading it, so `ssh` never
/// stalls on a full pipe, as long as the session lasts.
fn keep_stderr(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut kept = std::collections::VecDeque::with_capacity(STDERR_LIMIT);
        if let Some(mut pipe) = pipe {
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let incoming = &buf[..n];
                if incoming.len() >= STDERR_LIMIT {
                    kept.clear();
                    kept.extend(&incoming[incoming.len() - STDERR_LIMIT..]);
                } else {
                    let discard = (kept.len() + incoming.len()).saturating_sub(STDERR_LIMIT);
                    kept.drain(..discard);
                    kept.extend(incoming);
                }
            }
        }
        String::from_utf8_lossy(kept.make_contiguous()).into_owned()
    })
}

/// Logs in to `destination` once, probes it and, when it has a robotou server, connects to it
/// over the same login. Failures of the login are classified as for [`crate::Transport::run`]; a
/// host that did not run the POSIX probe is [`SshError::Failed`] (see the module's comment).
/// `timeout` ends the whole attempt, the connection to the server included, without the time the
/// user takes to answer a question; `cancel` stops it at once.
pub fn connect(
    ssh: &OpenSsh,
    destination: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Found, SshError> {
    check_destination(destination)?;
    if cancel.load(Ordering::SeqCst) {
        return Err(SshError::Cancelled);
    }
    let started = Instant::now();
    let plan = crate::address::Plan::for_login(ssh, destination, timeout, cancel);
    let mut attempt = Attempt {
        left: timeout.saturating_sub(started.elapsed()),
        reported: false,
    };
    let command = probe::workspace_command(plan.learn());
    let run = |attempt: &mut Attempt, mut extra: Vec<String>| {
        if cancel.load(Ordering::SeqCst) {
            return Err(SshError::Cancelled);
        }
        if attempt.left.is_zero() {
            return Err(SshError::TimedOut);
        }
        extra.extend(ssh.args(destination, &command));
        connect_once(ssh, destination, attempt, cancel, extra)
    };
    #[cfg(target_os = "linux")]
    let measured = ssh.measured_args(&plan, destination);
    #[cfg(not(target_os = "linux"))]
    let measured: Option<Vec<String>> = None;
    let (mut found, route) = if let Some(args) = measured {
        match run(&mut attempt, args) {
            Err(err) if !attempt.reported && crate::address::can_fallback(&err) => {
                #[cfg(target_os = "linux")]
                ssh.prefer_route(None);
                (run(&mut attempt, Vec::new())?, Some(SshRoute::Configured))
            }
            Ok(found) => (found, Some(SshRoute::Measured)),
            Err(err) => return Err(err),
        }
    } else if let Some((ip, args)) = plan.preferred(ssh) {
        match run(&mut attempt, args) {
            Err(err) if !attempt.reported && crate::address::can_fallback(&err) => {
                plan.cool_down(ip);
                (run(&mut attempt, Vec::new())?, Some(SshRoute::Fallback))
            }
            Ok(found) => {
                #[cfg(target_os = "linux")]
                let found = {
                    let mut connected = found;
                    connected.caps.network.authenticated_peer = Some(ip.into());
                    connected
                };
                (found, Some(SshRoute::Preferred))
            }
            Err(err) => return Err(err),
        }
    } else {
        (run(&mut attempt, Vec::new())?, None)
    };
    if !cancel.load(Ordering::SeqCst) {
        let saved = plan.remember(found.caps.network.workspace_ipv6);
        found.caps.network.ssh_route = route.unwrap_or(saved);
    }
    Ok(found)
}

struct Attempt {
    left: Duration,
    reported: bool,
}

fn connect_once(
    ssh: &OpenSsh,
    destination: &str,
    attempt: &mut Attempt,
    cancel: &AtomicBool,
    args: Vec<String>,
) -> Result<Found, SshError> {
    let (mut command, ticket, lease) = ssh.command(destination, args, cancel, true)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            ssh.done(ticket, RunEnd::Failed);
            return Err(match err.kind() {
                io::ErrorKind::NotFound => SshError::NotFound,
                _ => SshError::Failed(err.to_string()),
            });
        }
    };
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = keep_stderr(child.stderr.take());

    let (tx, steps) = channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let report = read_report(&mut reader);
        let serving = matches!(&report, Ok(caps) if caps.server.is_some());
        let _ = tx.send(Step::Report(report.map(Box::new)));
        // The same reader goes on: the server's first frame may already be in its buffer. On any
        // other end both pipes close, which ends what `ssh` runs.
        if serving {
            let _ = tx.send(Step::Linked(Client::over(reader, stdin)));
        }
    });

    let asking = || match (&ssh.options.askpass, &ticket) {
        (Some(askpass), Some(ticket)) => askpass.waits(ticket),
        _ => false,
    };
    let mut budget = Budget {
        left: attempt.left,
        last: Instant::now(),
        asking: &asking,
    };
    let result = settle(
        &mut child,
        &steps,
        stderr,
        &mut budget,
        cancel,
        &mut attempt.reported,
    );
    budget.tick();
    attempt.left = budget.left;
    // 255 is ssh's own failure. With any other code the login worked and the host does not run
    // the probe. (A timed out `ssh` is ended here, on Windows with a code too.)
    let logged_in = matches!(&result, Err(SshError::Failed(_)))
        && matches!(child.try_wait(), Ok(Some(status)) if status.code().is_some_and(|c| c != 255));
    let (mut caps, client) = if logged_in {
        ssh.done(ticket, RunEnd::Succeeded);
        result?
    } else {
        ssh.finish(ticket, result)?
    };
    #[cfg(target_os = "linux")]
    {
        caps.network.endpoint = crate::route::endpoint(&command);
    }
    if let Some(file) = &lease {
        caps.network.interface = std::fs::read_to_string(file.path())
            .ok()
            .filter(|s| !s.is_empty());
    }
    Ok(Found {
        caps,
        server: client
            .map(|client| client.map(|client| Link::over_child(client, child).with_lease(lease))),
    })
}

/// The steps of [`connect`] after `ssh` is running: the report, and the client when the host
/// has a server. `child` is ended, unless the client is there to use it.
fn settle(
    child: &mut Child,
    steps: &Receiver<Step>,
    stderr: thread::JoinHandle<String>,
    budget: &mut Budget,
    cancel: &AtomicBool,
    reported: &mut bool,
) -> Result<(Capabilities, Option<io::Result<Client>>), SshError> {
    let caps = match next(steps, child, budget, cancel)? {
        Step::Report(Ok(caps)) => *caps,
        Step::Report(Err(what)) => {
            // Gone without a report: the login failed, or the host does not run the POSIX probe.
            let status = wait(child, budget.left, cancel, budget.asking)?;
            let said = stderr.join().unwrap_or_default();
            return Err(match status {
                Some(255) => classify(&said),
                Some(0) => SshError::Failed(what),
                _ => probe::exited(status, &said),
            });
        }
        Step::Linked(_) => unreachable!("the report comes first"),
    };
    *reported = true;
    if caps.server.is_none() {
        // Nothing to serve: the probe is over, and its exit says whether it went well.
        let status = wait(child, budget.left, cancel, budget.asking)?;
        if status != Some(0) {
            let said = stderr.join().unwrap_or_default();
            return Err(match status {
                Some(255) => classify(&said),
                _ => probe::exited(status, &said),
            });
        }
        return Ok((caps, None));
    }
    match next(steps, child, budget, cancel)? {
        Step::Linked(client) => {
            if client.is_err() {
                stop(child);
            }
            Ok((caps, Some(client)))
        }
        Step::Report(_) => unreachable!("one report"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: &str = "robotou-probe-begin\nos=Linux\narch=x86_64\nserver=/h/.robotou/bin/robotou\nrobotou-probe-end\n";

    /// Gives its chunks one `read` at a time, as a pipe may.
    struct Chunks(std::collections::VecDeque<Vec<u8>>);

    impl Read for Chunks {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(mut chunk) = self.0.pop_front() else {
                return Ok(0);
            };
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            if n < chunk.len() {
                self.0.push_front(chunk.split_off(n));
            }
            Ok(n)
        }
    }

    fn chunks(parts: &[&[u8]]) -> BufReader<Chunks> {
        BufReader::new(Chunks(parts.iter().map(|p| p.to_vec()).collect()))
    }

    fn rest(reader: &mut impl Read) -> Vec<u8> {
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        rest
    }

    #[test]
    fn the_diagnostic_tail_preserves_crlf_and_split_unicode() {
        for ending in [
            "Permission denied (publickey,password).\r\n",
            "Host key verification failed.\r\n",
            "Connection reset by peer\r\n",
        ] {
            let input = format!("{}\r\n{ending}", "案内".repeat(STDERR_LIMIT));
            let expected = String::from_utf8_lossy(&input.as_bytes()[input.len() - STDERR_LIMIT..]);
            for chunk in [1, 7, 4096, STDERR_LIMIT + 1] {
                let pipe = Chunks(input.as_bytes().chunks(chunk).map(Vec::from).collect());
                let said = keep_stderr(Some(pipe)).join().unwrap();
                assert_eq!(said, expected);
                assert_eq!(classify(&said), classify(ending));
            }
        }
    }

    #[test]
    fn a_long_banner_does_not_hide_the_authentication_failure() {
        let banner = vec![b'x'; STDERR_LIMIT + 100];
        let denied = b"\nPermission denied (publickey,password).\n".to_vec();
        let said = keep_stderr(Some(Chunks([banner, denied].into())))
            .join()
            .unwrap();
        assert!(said.len() <= STDERR_LIMIT);
        assert!(said.ends_with("Permission denied (publickey,password).\n"));
        assert!(matches!(classify(&said), SshError::AuthRequired(_)));
    }

    #[test]
    fn the_protocol_after_the_report_in_the_same_chunk_is_not_lost() {
        let mut input = REPORT.as_bytes().to_vec();
        input.extend_from_slice(b"\x00\x01protocol\nbytes\xff");
        let mut reader = chunks(&[&input]);
        let caps = read_report(&mut reader).unwrap();
        assert_eq!(caps.server.as_deref(), Some("/h/.robotou/bin/robotou"));
        assert_eq!(rest(&mut reader), b"\x00\x01protocol\nbytes\xff");
    }

    #[test]
    fn a_report_split_across_chunks_is_read_whole() {
        let bytes = REPORT.as_bytes();
        // Cut in the middle of a line and of the end marker; the protocol follows the last part.
        let (first, second) = bytes.split_at(30);
        let (second, third) = second.split_at(second.len() - 6);
        let mut tail = third.to_vec();
        tail.extend_from_slice(b"FRAME");
        let mut reader = chunks(&[first, second, &tail]);
        assert_eq!(read_report(&mut reader).unwrap().os, "Linux");
        assert_eq!(rest(&mut reader), b"FRAME");
    }

    #[test]
    fn a_banner_before_the_marker_is_ignored() {
        let input =
            format!("Welcome to dev!\r\nrobotou-probe-end\n\u{fffd} not text\n{REPORT}FRAME");
        let mut reader = chunks(&[input.as_bytes()]);
        assert_eq!(read_report(&mut reader).unwrap().arch, "x86_64");
        assert_eq!(rest(&mut reader), b"FRAME");
    }

    #[test]
    fn a_host_without_a_server_reports_none_and_nothing_follows() {
        let mut reader = chunks(&[b"robotou-probe-begin\nos=Linux\nrobotou-probe-end\n"]);
        assert_eq!(read_report(&mut reader).unwrap().server, None);
        assert_eq!(rest(&mut reader), b"");
    }

    #[test]
    fn output_that_ends_midway_is_an_error() {
        for cut in [
            "",
            "Welcome\n",
            "robotou-probe-begin\nos=Linux\n",
            "robotou-probe-begin\nos=Linux\nrobotou-probe-en",
        ] {
            let mut reader = chunks(&[cut.as_bytes()]);
            assert!(read_report(&mut reader).is_err(), "{cut:?}");
        }
    }

    #[test]
    fn endless_output_without_a_marker_is_stopped() {
        let line = vec![b'x'; 1024];
        let mut reader = chunks(&vec![&line[..]; 400]);
        assert!(read_report(&mut reader).is_err());
    }

    #[test]
    fn the_serving_probe_keeps_the_input_for_the_server() {
        let script = probe::serving_command();
        assert!(script.contains("exec 3<&0"), "{script}");
        assert!(script.contains("server stdio <&3 3<&-"), "{script}");
        assert!(!probe::command().contains("stdio"));
    }
}

//! Use the signed-in worker socket for IDLE. Interrupt the wait, never a
//! normal command or a mutation. No second login and no socket clone.
use super::*;
use crate::worker::watch::Ticket;
use imap::extensions::idle::{SetReadTimeout, WaitOutcome};
use imap::types::UnsolicitedResponse;
use std::io::{self, ErrorKind};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(200);
const HANDSHAKE: Duration = Duration::from_secs(4);
const RENEW: Duration = Duration::from_secs(25 * 60);

#[derive(Clone, Default)]
pub(super) struct Gate(Arc<Mutex<Option<Ticket>>>);

pub(super) struct Wire {
    stream: Stream,
    gate: Gate,
    phase: Phase,
    since: Instant,
}

#[derive(PartialEq, Eq)]
enum Phase {
    Normal,
    Starting,
    AwaitingContinuation,
    Waiting,
    Finishing,
}
impl std::fmt::Debug for Wire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IMAP transport")
    }
}
impl Wire {
    pub(super) fn new(stream: Stream, gate: &Gate) -> Self {
        Self {
            stream,
            gate: gate.clone(),
            phase: Phase::Normal,
            since: Instant::now(),
        }
    }
    fn deadline(&self, d: Duration) -> io::Result<()> {
        let tcp = match &self.stream {
            Stream::Plain(s) => s,
            Stream::Tls(s) => &s.sock,
        };
        tcp.set_read_timeout(Some(d))
    }
}

impl SetReadTimeout for Wire {
    fn set_read_timeout(&mut self, interval: Option<Duration>) -> imap::Result<()> {
        self.since = Instant::now();
        self.phase = if interval.is_some() {
            Phase::Waiting
        } else {
            Phase::Finishing
        };
        // The library resets to None before DONE. Bound that exchange too.
        self.deadline(POLL)?;
        Ok(())
    }
}
impl Read for Wire {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.phase == Phase::Normal {
            return self.stream.read(buf);
        }
        loop {
            let elapsed = self.since.elapsed();
            if self.phase == Phase::Waiting {
                if elapsed >= RENEW
                    || self
                        .gate
                        .0
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_none_or(Ticket::interrupted)
                {
                    return Err(ErrorKind::TimedOut.into());
                }
            } else if self.phase == Phase::AwaitingContinuation
                && self
                    .gate
                    .0
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_none_or(|t| !t.unlocked())
            {
                // The server never accepted IDLE. Abandon the socket on
                // lock without sending DONE outside a continuation.
                return Err(ErrorKind::ConnectionAborted.into());
            } else if elapsed >= HANDSHAKE {
                return Err(ErrorKind::TimedOut.into());
            }
            match self.stream.read(buf) {
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue
                }
                result => return result,
            }
        }
    }
}
impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let active = self.gate.0.lock().unwrap().is_some();
        if active && self.phase == Phase::Normal {
            self.deadline(POLL)?;
            self.phase = Phase::Starting;
            self.since = Instant::now();
        } else if self.phase == Phase::AwaitingContinuation {
            // The IDLE handle sends DONE even if init failed. BufStream may
            // combine DONE with CRLF and retry on drop after the gate clears.
            // No writes at all are legal until the server accepts IDLE.
            return Err(ErrorKind::InvalidData.into());
        } else if !active && self.phase != Phase::Normal {
            self.deadline(net::TIMEOUT)?;
            self.phase = Phase::Normal;
        }
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()?;
        if self.phase == Phase::Starting {
            self.phase = Phase::AwaitingContinuation;
        }
        Ok(())
    }
}

impl Imap {
    pub(crate) fn supports_idle(&mut self) -> Result<bool, MailError> {
        if let Some(supported) = self.idle_capable {
            return Ok(supported);
        }
        let supported = self
            .session
            .capabilities()
            .map_err(imap_err("CAPABILITY"))?
            .has_str("IDLE");
        self.idle_capable = Some(supported);
        Ok(supported)
    }

    pub(crate) fn unseen(&mut self, folder: &str) -> Result<Option<(u32, u32, u32)>, MailError> {
        let status = self
            .session
            .status(folder, "(MESSAGES UIDVALIDITY UNSEEN)")
            .map_err(imap_err("STATUS"))?;
        Ok(match (status.uid_validity, status.unseen) {
            (Some(epoch), Some(n)) if epoch != 0 && n <= status.exists => {
                Some((epoch, status.exists, n))
            }
            _ => None,
        })
    }

    pub(crate) fn changed_while_busy(&mut self) -> bool {
        use UnsolicitedResponse::*;
        self.session
            .take_all_unsolicited()
            .any(|event| matches!(event, Exists(_) | Expunge(_) | Fetch { .. }))
    }

    pub(crate) fn wait_inbox(&mut self, ticket: Ticket) -> Result<bool, MailError> {
        *self.gate.0.lock().unwrap() = Some(ticket);
        let mut bye = false;
        let result = {
            let mut handle = self.session.idle();
            handle.timeout(RENEW).keepalive(false).wait_while(|event| {
                use UnsolicitedResponse::*;
                bye = matches!(event, Bye { .. });
                !matches!(event, Exists(_) | Expunge(_) | Fetch { .. } | Bye { .. })
            })
        };
        let active = self.gate.0.lock().unwrap().take();
        if !active.is_some_and(|t| t.unlocked()) || bye {
            return Err(MailError::Io("IMAP IDLE ended".into()));
        }
        let outcome = result.map_err(imap_err("IDLE"))?;
        // Handle::drop discards DONE errors. Restore the ordinary deadline
        // and verify command alignment before any queued mutation can run.
        self.session.noop().map_err(imap_err("NOOP"))?;
        Ok(outcome == WaitOutcome::MailboxChanged)
    }
}

//! Sessions that come back after a lost connection: a remote terminal runs
//! `ssh -tt <host> -- tmux new-session -A -s <name>`, so running the same command again reattaches
//! to the same tmux session on the host, and whatever ran in it kept running meanwhile.
//!
//! A session is started again only after its process has ended, so there is never more than one
//! process (and never a second reconnect) per session. It is started again only when the
//! connection was lost (`ssh` exits with 255, or the process was killed); any other exit (the user
//! typed `exit`, the tmux session was closed) ends it for good. Attempts wait 1 s, then twice as
//! long each time up to 30 s, and the wait resets once a run lasts long enough. After
//! [`robotou_core::RECONNECT_TRIES`] failed tries in a row it gives up; a host session that ended
//! only for want of the shared connection is made due once when that connection comes back.

use robotou_core::t;
use std::time::{Duration, Instant};

/// A run shorter than this counts as a failed attempt for the backoff.
const STABLE: Duration = Duration::from_secs(5);
const MAX_DELAY: Duration = Duration::from_secs(30);

/// Where a relaunchable session stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelaunchState {
    /// Its process runs (or has just ended and is being looked at).
    Running,
    /// An attachment is waiting for the host to answer.
    Connecting,
    /// The connection was lost; the command runs again at this time.
    Waiting(Instant),
    /// It ended for good, with this description.
    Ended(String),
}

/// How to start a session again.
#[derive(Debug, Clone)]
pub struct Relaunch {
    pub program: String,
    pub args: Vec<String>,
    pub state: RelaunchState,
    /// Short runs in a row, for the backoff.
    failures: u32,
    started: Instant,
    initial: Duration,
    /// How many times the command was started, the first time included.
    pub launches: u32,
    /// Never started again: its process ending ends the session (a remote shell without tmux,
    /// which a new connection could not bring back).
    pub once: bool,
    /// It ended because its program did (the user typed `exit`, the tmux session was closed), not
    /// because the connection was lost: its sub-tab can go.
    pub ended_by_itself: bool,
    /// It is waiting, or gave up, only because the connection was unavailable.
    retry_when_connected: bool,
}

impl Relaunch {
    /// A session just started with `program` and `args`; the first retry waits `initial`.
    pub fn new(program: &str, args: &[String], initial: Duration) -> Relaunch {
        Relaunch {
            program: program.to_string(),
            args: args.to_vec(),
            state: RelaunchState::Running,
            failures: 0,
            started: Instant::now(),
            initial,
            launches: 1,
            once: false,
            ended_by_itself: false,
            retry_when_connected: false,
        }
    }

    /// A host attachment on its way. It counts as a launch only once it succeeds.
    pub fn pending(program: &str, args: &[String], initial: Duration) -> Relaunch {
        let mut relaunch = Relaunch::new(program, args, initial);
        relaunch.state = RelaunchState::Connecting;
        relaunch.launches = 0;
        relaunch
    }

    /// The process ended at `now` with `code` (or was killed when `signal` is set). Returns the
    /// note to show on the screen.
    /// Another robotou took the session for itself: it runs on, shown there, and is not shown
    /// here again until asked for.
    pub fn taken(&mut self) -> String {
        let how =
            t!("another robotou took this terminal; it runs on (Sessions shows it here again)");
        self.retry_when_connected = false;
        self.state = RelaunchState::Ended(how.clone());
        format!("\r\n[robotou: {how}]\r\n")
    }

    pub fn ended(&mut self, code: u32, signal: Option<&str>, now: Instant) -> String {
        let lost = signal.is_some() || code == 255;
        if self.once && lost {
            let how = t!("the connection was lost, and this shell cannot come back");
            self.retry_when_connected = false;
            self.state = RelaunchState::Ended(how.clone());
            return format!("\r\n[robotou: {how}]\r\n");
        }
        if !lost {
            self.ended_by_itself = true;
            self.retry_when_connected = false;
            let how = if code == 0 {
                t!("the session ended")
            } else {
                t!("the session ended with code {code}", code)
            };
            self.state = RelaunchState::Ended(how.clone());
            return format!("\r\n[robotou: {how}]\r\n");
        }
        self.retry_when_connected = true;
        if now.duration_since(self.started) >= STABLE {
            self.failures = 0;
        }
        self.failures += 1;
        if let Some(note) = self.give_up() {
            return note;
        }
        let delay = self.delay();
        self.state = RelaunchState::Waiting(now + delay);
        let seconds = delay.as_secs_f32().ceil() as u64;
        format!(
            "\r\n[robotou: {}]\r\n",
            t!("connection lost; reconnecting in {seconds}s", seconds)
        )
    }

    /// The wait before the next attempt.
    fn delay(&self) -> Duration {
        let factor = 2u32.saturating_pow(self.failures.saturating_sub(1).min(16));
        self.initial.saturating_mul(factor).min(MAX_DELAY)
    }

    /// Whether an attempt is due at `now`.
    pub fn due(&self, now: Instant) -> bool {
        matches!(self.state, RelaunchState::Waiting(at) if now >= at)
    }

    /// An attachment attempt has started. Another tick must not start it again.
    pub fn connecting(&mut self) {
        self.retry_when_connected = false;
        self.state = RelaunchState::Connecting;
    }

    /// The command was started again at `now`.
    pub fn relaunched(&mut self, now: Instant) {
        self.state = RelaunchState::Running;
        self.started = now;
        self.launches += 1;
        self.retry_when_connected = false;
    }

    /// The host refused an attachment for a reason reconnecting will not fix.
    pub fn refused(&mut self, why: String) {
        self.retry_when_connected = false;
        self.state = RelaunchState::Ended(why);
    }

    /// The command could not be started at `now`: wait longer and try again. Returns the note
    /// that says retries are exhausted, when this was the last attempt.
    pub fn launch_failed(&mut self, now: Instant) -> Option<String> {
        self.retry_when_connected = true;
        self.failures += 1;
        let gave_up = self.give_up();
        if gave_up.is_none() {
            self.state = RelaunchState::Waiting(now + self.delay());
        }
        gave_up
    }

    /// Manually retries a terminal that gave up before it could attach.
    pub fn retry_now(&mut self, now: Instant) -> bool {
        if !self.retry_when_connected {
            return false;
        }
        self.failures = 0;
        self.state = RelaunchState::Waiting(now);
        true
    }

    /// A connection is ready: a terminal waiting for only that tries on the next tick, including
    /// one that had given up. A session that ended or was taken stays ended.
    pub fn connection_ready(&mut self, now: Instant) {
        if !self.once {
            self.retry_now(now);
        }
    }

    /// After [`robotou_core::RECONNECT_TRIES`] failed tries in a row it stops, so a host that is
    /// gone is not dialled forever. Returns the note to show when it did.
    fn give_up(&mut self) -> Option<String> {
        if self.failures <= robotou_core::RECONNECT_TRIES {
            return None;
        }
        let how = t!(
            "the connection was lost; gave up after {tries} tries (the session on the host keeps \
             running: `remote terminal` reattaches)",
            tries = robotou_core::RECONNECT_TRIES
        );
        self.state = RelaunchState::Ended(how.clone());
        Some(format!("\r\n[robotou: {how}]\r\n"))
    }

    /// The sub-tab's suffix: `(reconnecting in 3s)` or `(ended)`.
    pub fn label(&self, now: Instant) -> Option<String> {
        match &self.state {
            RelaunchState::Running => None,
            RelaunchState::Connecting => Some(t!("(connecting…)")),
            RelaunchState::Waiting(at) => Some(t!(
                "(reconnecting in {seconds}s)",
                seconds = at.saturating_duration_since(now).as_secs() + 1
            )),
            RelaunchState::Ended(_) => Some(t!("(ended)")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_connection_is_retried_with_a_growing_wait_and_a_real_exit_is_not() {
        let start = Instant::now();
        let mut r = Relaunch::new("ssh", &[], Duration::from_secs(1));
        assert!(r.ended(255, None, start).contains("reconnecting in 1s"));
        assert!(!r.due(start));
        assert!(r.due(start + Duration::from_secs(1)));
        r.relaunched(start + Duration::from_secs(1));
        // It failed again at once: the wait doubles.
        assert!(r
            .ended(255, None, start + Duration::from_secs(2))
            .contains("reconnecting in 2s"));
        r.relaunched(start + Duration::from_secs(4));
        // Killed (a signal) counts as lost too; after a long run the wait starts over.
        let later = start + Duration::from_secs(60);
        assert!(r
            .ended(1, Some("SIGKILL"), later)
            .contains("reconnecting in 1s"));
        r.relaunched(later + Duration::from_secs(1));
        assert_eq!(r.launches, 4);

        // `exit` in the session ends it for good.
        assert!(r
            .ended(0, None, later + Duration::from_secs(2))
            .contains("the session ended"));
        assert!(!r.due(later + Duration::from_secs(100)));
        assert_eq!(r.label(later), Some("(ended)".into()));
    }

    #[test]
    fn a_run_once_session_is_never_started_again() {
        let now = Instant::now();
        let mut r = Relaunch::new("ssh", &[], Duration::from_secs(1));
        r.once = true;
        assert!(r.ended(255, None, now).contains("cannot come back"));
        assert!(!r.due(now + Duration::from_secs(100)));
    }

    #[test]
    fn the_wait_is_capped() {
        let now = Instant::now();
        let mut r = Relaunch::new("ssh", &[], Duration::from_secs(1));
        r.failures = 10;
        assert_eq!(r.delay(), MAX_DELAY);
        let _ = now;
    }

    #[test]
    fn after_three_failed_tries_in_a_row_it_gives_up() {
        let mut now = Instant::now();
        let mut r = Relaunch::new("ssh", &[], Duration::from_secs(1));
        for _ in 0..robotou_core::RECONNECT_TRIES {
            assert!(r.ended(255, None, now).contains("reconnecting"));
            now += Duration::from_secs(60);
            assert!(r.due(now));
            r.relaunched(now);
        }
        // Each run failed at once; the next loss is one too many.
        assert!(r.ended(255, None, now).contains("gave up after 3 tries"));
        assert!(!r.due(now + Duration::from_secs(600)));
        assert_eq!(r.label(now), Some("(ended)".into()));
        // A start that fails counts the same way.
        let mut s = Relaunch::new("ssh", &[], Duration::from_secs(1));
        for _ in 0..robotou_core::RECONNECT_TRIES {
            assert!(s.launch_failed(now).is_none());
        }
        assert!(s
            .launch_failed(now)
            .unwrap()
            .contains("gave up after 3 tries"));
        assert!(matches!(s.state, RelaunchState::Ended(_)));
    }

    #[test]
    fn a_ready_connection_revives_only_a_terminal_that_gave_up_on_it() {
        let mut now = Instant::now();
        let mut lost = Relaunch::new("robotou:host", &[], Duration::from_secs(1));
        for _ in 0..=robotou_core::RECONNECT_TRIES {
            let _ = lost.launch_failed(now);
            now += Duration::from_secs(60);
        }
        assert!(matches!(lost.state, RelaunchState::Ended(_)));
        lost.connection_ready(now);
        assert!(lost.due(now));

        let mut ended = Relaunch::new("robotou:host", &[], Duration::from_secs(1));
        ended.ended(0, None, now);
        ended.connection_ready(now);
        assert!(matches!(ended.state, RelaunchState::Ended(_)));

        let mut taken = Relaunch::new("robotou:host", &[], Duration::from_secs(1));
        taken.taken();
        taken.connection_ready(now);
        assert!(matches!(taken.state, RelaunchState::Ended(_)));
    }

    #[test]
    fn connection_readiness_does_not_relabel_an_attachment_in_progress() {
        let now = Instant::now();
        let mut r = Relaunch::pending("robotou:host", &[], Duration::from_secs(1));
        let _ = r.launch_failed(now);
        r.connecting();
        r.connection_ready(now);
        assert_eq!(r.state, RelaunchState::Connecting);
    }

    #[test]
    fn a_session_taken_elsewhere_ends_here_with_a_note_and_is_not_retried() {
        let mut r = Relaunch::new("robotou:host", &[], Duration::from_secs(1));
        let note = r.taken();
        assert!(
            note.contains("another robotou took this terminal"),
            "{note}"
        );
        assert!(matches!(r.state, RelaunchState::Ended(_)));
        assert!(!r.due(Instant::now() + Duration::from_secs(3600)));
        assert!(!r.ended_by_itself, "its tab stays, with the note");
    }
}

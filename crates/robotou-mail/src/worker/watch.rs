//! One monitor on the account worker's own IMAP connection. Reconnection
//! runs on the same queue and uses the same credential owner as user work.
use super::*;
use crate::sync::Mode;
use robotou_otp::Keyring;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};
use std::time::{Duration, Instant};

struct Lease {
    route: Option<Arc<service::Route>>,
    ring: Weak<Keyring>,
    generation: u64,
    alive: AtomicBool,
}
impl Lease {
    fn valid(&self) -> bool {
        self.alive.load(Ordering::Acquire)
            && self
                .ring
                .upgrade()
                .is_some_and(|r| r.is_generation_unlocked(self.generation))
    }
}

#[derive(Default, Clone)]
pub(super) struct Control {
    wake: Arc<AtomicBool>,
    lease: Arc<Mutex<Option<Arc<Lease>>>>,
}

#[derive(Clone)]
pub(crate) struct Ticket {
    lease: Arc<Lease>,
    wake: Arc<AtomicBool>,
}
impl Ticket {
    pub(crate) fn unlocked(&self) -> bool {
        self.lease
            .ring
            .upgrade()
            .is_some_and(|r| r.is_generation_unlocked(self.lease.generation))
    }
    pub(crate) fn interrupted(&self) -> bool {
        self.wake.load(Ordering::Acquire) || !self.lease.valid()
    }
}

impl Control {
    pub(super) fn reset(&self) {
        self.wake.store(false, Ordering::Release);
    }
    pub(super) fn interrupt(&self) {
        self.wake.store(true, Ordering::Release);
    }
    fn ticket(&self) -> Option<Ticket> {
        let lease = self.lease.lock().unwrap().clone()?;
        lease.valid().then(|| Ticket {
            lease,
            wake: self.wake.clone(),
        })
    }
}

impl Worker {
    pub fn watch_inbox(&self, active: Option<(&Arc<Keyring>, u64)>) {
        let mut slot = self.control.lease.lock().unwrap();
        if active.is_none()
            && slot
                .as_ref()
                .is_some_and(|old| !service::same(&old.route, &self.route))
        {
            return;
        }
        match (&*slot, active) {
            (None, None) => return,
            (Some(old), Some((ring, generation)))
                if service::same(&old.route, &self.route)
                    && old.generation == generation
                    && old.ring.ptr_eq(&Arc::downgrade(ring)) =>
            {
                return
            }
            _ => {}
        }
        if let Some(old) = slot.take() {
            old.alive.store(false, Ordering::Release);
        }
        *slot = active.map(|(ring, generation)| {
            Arc::new(Lease {
                route: self.route.clone(),
                ring: Arc::downgrade(ring),
                generation,
                alive: AtomicBool::new(true),
            })
        });
        if active.is_none() {
            if let Some(local) = self.local() {
                local.mode(Mode::Manual);
            }
        }
        drop(slot);
        let _ = self.tx.send(None);
        self.control.interrupt();
    }
    pub fn watching(&self) -> bool {
        self.control
            .ticket()
            .is_some_and(|t| service::same(&t.lease.route, &self.route))
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(route) = &self.route {
            route.alive.store(false, Ordering::Release);
        }
        self.watch_inbox(None);
    }
}

pub(super) type Warm = Option<(String, u32, Vec<Summary>)>;

/// STATUS UNSEEN is a count. SELECT's UNSEEN response is a sequence number.
pub(super) fn count(
    imap: &mut Imap,
    folder: &str,
    epoch: u32,
    total: u32,
    messages: &[Summary],
) -> Result<Option<u32>, MailError> {
    if messages.len() == total as usize
        && messages.iter().all(|m| m.uid != 0)
        && messages
            .iter()
            .map(|m| m.uid)
            .collect::<std::collections::HashSet<_>>()
            .len()
            == messages.len()
    {
        return Ok(Some(messages.iter().filter(|m| !m.seen).count() as u32));
    }
    if epoch == 0 {
        return Ok(None);
    }
    match imap.unseen(folder) {
        Err(e) if e.is_connection() => Err(e),
        Ok(Some((v, size, n))) if v == epoch && size == total => Ok(Some(n)),
        _ => Ok(None),
    }
}

impl Ticket {
    fn local(&self) -> Option<Arc<crate::offline::Local>> {
        self.lease.route.as_ref()?.local()
    }
    fn mode(&self, mode: Mode) {
        if self.lease.valid() {
            if let Some(local) = self.local() {
                local.mode(mode);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Monitor {
    retry: Option<Instant>,
    failures: u32,
    folders: VecDeque<String>,
    check_folder: bool,
    last_folder: Option<Instant>,
    pub(super) refresh: bool,
    last: Option<Instant>,
}

impl Monitor {
    pub(super) fn disconnected(&mut self, control: &Control) {
        let Some(ticket) = control.ticket() else {
            return;
        };
        self.backoff(&ticket, false);
    }

    fn backoff(&mut self, ticket: &Ticket, refused: bool) {
        if !ticket.lease.valid() {
            return;
        }
        let base = if refused {
            60
        } else {
            (4u64 << self.failures.min(4)).min(60)
        };
        use std::hash::BuildHasher;
        let jitter = std::hash::RandomState::new().hash_one(self.failures) % 1000;
        self.retry = Some(Instant::now() + Duration::from_millis(base * 1000 + jitter));
        self.failures = self.failures.saturating_add(1);
        self.refresh = true;
        if let Some(local) = ticket.local() {
            local.disconnected();
        }
        ticket.mode(if refused {
            Mode::Polling
        } else {
            Mode::Reconnecting
        });
    }

    pub(super) fn delay(&self, control: &Control) -> Option<Duration> {
        control.ticket()?;
        Some(self.retry?.saturating_duration_since(Instant::now()))
    }

    pub(super) fn observe(&mut self, reply: &Reply, background: bool) {
        if let Reply::Folders(folders) = reply {
            let next = self.folders.front().cloned();
            self.folders = folders
                .iter()
                .filter(|f| !f.name.eq_ignore_ascii_case("INBOX"))
                .take(128)
                .map(|f| f.name.clone())
                .collect();
            if let Some(pos) = next.and_then(|name| self.folders.iter().position(|f| *f == name)) {
                self.folders.rotate_left(pos);
            }
        }
        if background && matches!(reply, Reply::Inbox { .. } | Reply::List { .. }) {
            self.check_folder = true;
        }
    }

    /// Work only when the interactive queue is empty. Timeouts wake the
    /// queue; a new job or lease change always interrupts a pending retry.
    pub(super) fn wait(&mut self, state: &mut State, warm: &mut Warm, control: &Control) -> bool {
        let Some(ticket) = control.ticket() else {
            self.retry = None;
            self.failures = 0;
            return false;
        };
        if self.retry.is_some_and(|when| Instant::now() < when) {
            return false;
        }
        if ticket.interrupted() {
            return true;
        }
        let retrying = self.retry.take().is_some();
        let replies = ticket
            .lease
            .route
            .as_ref()
            .map_or(&state.replies, |r| &r.replies)
            .clone();
        if state.imap.is_none() && retrying && !ticket.interrupted() {
            state.replies = replies.clone();
            let mut connect = || -> Result<Imap, MailError> {
                let credentials = state.credentials()?;
                if let Some(route) = &ticket.lease.route {
                    route.update(&state.account);
                }
                if !ticket.lease.valid() {
                    return Err(MailError::SignIn("locked".into()));
                }
                let mut imap = Imap::connect(&state.account.imap, &credentials)?;
                imap.contacts = state.contacts.clone();
                Ok(imap)
            };
            match connect() {
                Ok(imap) if ticket.lease.valid() => state.imap = Some(imap),
                Err(e) if e.is_connection() => {
                    self.backoff(&ticket, false);
                    return false;
                }
                _ => {
                    // Authentication failures wait for scheduled or user work.
                    ticket.mode(Mode::Polling);
                    return false;
                }
            }
        }
        let Some(imap) = state.imap.as_mut() else {
            return false;
        };
        if self.check_folder && !ticket.interrupted() {
            self.check_folder = false;
            if self
                .last_folder
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
            {
                if let (Some(local), Some(name)) = (ticket.local(), self.folders.pop_front()) {
                    self.last_folder = Some(Instant::now());
                    self.folders.push_back(name.clone());
                    let status = imap.unseen(&name);
                    if ticket.lease.valid() {
                        local.status(&name, status.as_ref().ok().copied().flatten());
                    }
                    if status.is_err_and(|e| e.is_connection()) {
                        state.imap = None;
                        self.backoff(&ticket, false);
                    }
                    return true;
                }
            }
        }
        match self.cycle(imap, warm, ticket.clone(), &replies) {
            Ok(again) => again,
            Err(e) => {
                state.imap = None;
                self.backoff(&ticket, !e.is_connection());
                false
            }
        }
    }

    fn cycle(
        &mut self,
        imap: &mut Imap,
        warm: &mut Warm,
        ticket: Ticket,
        replies: &Sender<Reply>,
    ) -> Result<bool, MailError> {
        if ticket.interrupted() {
            return Ok(true);
        }
        let idle = imap.supports_idle()?;
        if !idle {
            ticket.mode(Mode::Polling);
            if !self.refresh {
                return Ok(false);
            }
        }
        if ticket.interrupted() {
            return Ok(true);
        }
        if imap.selected_uid_validity("INBOX").is_none()
            || self.refresh
            || imap.changed_while_busy()
        {
            // Coalesce a burst of EXISTS/FETCH indications without starving
            // interactive requests. Refresh the page, not just its badge.
            if let Some(last) = self.last {
                while last.elapsed() < Duration::from_millis(500) {
                    if ticket.interrupted() {
                        return Ok(true);
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
            let automation = ticket
                .local()
                .and_then(|l| Some((l.automation_token()?, l)));
            let (mut messages, mut total, mut uid_validity) = match warm {
                Some((name, v, rows)) if name == "INBOX" => {
                    imap.refresh_page("INBOX", 50, *v, rows)?
                }
                _ => imap.list("INBOX", 50)?,
            };
            self.last = Some(Instant::now());
            self.refresh = false;
            if !ticket.lease.valid() {
                return Ok(true);
            }
            if let Some((version, local)) = automation {
                if local.automate(imap, version, uid_validity, &messages, total, || {
                    ticket.lease.valid() && ticket.lease.route.as_ref().is_some_and(|r| r.valid())
                })? {
                    if !ticket.lease.valid() {
                        return Ok(true);
                    }
                    (messages, total, uid_validity) = imap.list("INBOX", 50)?;
                }
            }
            *warm = Some(("INBOX".into(), uid_validity, messages.clone()));
            let unread = count(imap, "INBOX", uid_validity, total, &messages)?;
            let update = Reply::Inbox {
                folder: "INBOX".into(),
                messages,
                total,
                uid_validity,
                unread,
                push: true,
            };
            if ticket.lease.valid() {
                if let Some(local) = ticket.local() {
                    local.publish(&update, unread, false);
                }
                let _ = replies.send(update);
            }
            if uid_validity == 0 {
                ticket.mode(Mode::Polling);
                self.retry = Some(Instant::now() + Duration::from_secs(60));
                return Ok(false);
            }
            return Ok(true);
        }
        ticket.mode(Mode::Idle);
        let changed = imap.wait_inbox(ticket.clone())?;
        self.failures = 0;
        self.refresh = changed || !ticket.interrupted();
        Ok(true)
    }
}

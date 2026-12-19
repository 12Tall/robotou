//! Process-local, generation-scoped owners. The registry itself never owns
//! credentials. Each subscriber has a private reply channel; only the active
//! reader can receive unsolicited changes.
use super::*;
use robotou_otp::Keyring;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};

static SERVICES: Mutex<Vec<Weak<Service>>> = Mutex::new(Vec::new());

pub(super) struct Service {
    path: PathBuf,
    ring: Weak<Keyring>,
    generation: u64,
    account: Mutex<Account>,
    contacts: Arc<crate::contacts::Book>,
    local: Arc<crate::offline::Local>,
    announced: Mutex<Option<(u32, u32)>>,
    tx: Sender<Option<QueuedRequest>>,
    control: watch::Control,
    thread: thread::JoinHandle<()>,
}

pub(super) struct Route {
    pub replies: Sender<Reply>,
    pub counts: bool,
    pub alive: AtomicBool,
    service: Weak<Service>,
}
impl Route {
    pub(super) fn local(&self) -> Option<Arc<crate::offline::Local>> {
        Some(self.service.upgrade()?.local.clone())
    }
    pub fn valid(&self) -> bool {
        self.alive.load(Ordering::Acquire)
            && self.service.upgrade().is_some_and(|s| {
                s.ring
                    .upgrade()
                    .is_some_and(|r| r.is_generation_unlocked(s.generation))
            })
    }
    pub fn update(&self, account: &Account) {
        if let Some(s) = self.service.upgrade() {
            let mut current = s.account.lock().unwrap();
            if *current != *account {
                *current = account.clone();
            }
        }
    }
}
impl Worker {
    pub fn local(&self) -> Option<Arc<crate::offline::Local>> {
        self.service.as_ref().map(|s| s.local.clone())
    }

    pub fn contacts(&self) -> Option<Arc<crate::contacts::Book>> {
        self.service.as_ref().map(|s| s.contacts.clone())
    }

    /// Attach to the exact account snapshot in one unlocked profile. A new
    /// identity, password, generation or vault cannot inherit the old socket.
    pub fn shared(
        account: Account,
        path: &Path,
        ring: &Arc<Keyring>,
        generation: u64,
        counts: bool,
    ) -> Self {
        let mut entries = SERVICES.lock().unwrap();
        entries.retain(|w| w.strong_count() > 0);
        let weak = Arc::downgrade(ring);
        let service = entries
            .iter()
            .filter_map(Weak::upgrade)
            .find(|s| {
                s.path == path
                    && s.generation == generation
                    && s.ring.ptr_eq(&weak)
                    && !s.thread.is_finished()
                    && *s.account.lock().unwrap() == account
            })
            .unwrap_or_else(|| {
                let (tx, requests) = channel();
                let control = watch::Control::default();
                let signal = control.clone();
                let local = Arc::new(crate::offline::Local {
                    feed: Default::default(),
                    owner: crate::offline::Owner::from(&account),
                    client: crate::offline::Client::new(ring, generation, path),
                });
                let contacts = crate::contacts::Book::new(path, ring, generation, &account);
                let book = Arc::downgrade(&contacts);
                let snapshot = account.clone();
                let thread = thread::Builder::new()
                    .name("mail account".into())
                    .spawn(move || {
                        let (unused, _) = channel();
                        run(account, requests, unused, signal, false, book)
                    })
                    .expect("a thread starts");
                let service = Arc::new(Service {
                    path: path.into(),
                    ring: weak,
                    generation,
                    account: Mutex::new(snapshot),
                    announced: Mutex::default(),
                    tx,
                    control,
                    local,
                    contacts,
                    thread,
                });
                entries.push(Arc::downgrade(&service));
                service
            });
        let (replies, rx) = channel();
        let route = Arc::new(Route {
            replies,
            counts,
            alive: AtomicBool::new(true),
            service: Arc::downgrade(&service),
        });
        Self {
            rx,
            tx: service.tx.clone(),
            control: service.control.clone(),
            route: Some(route),
            service: Some(service),
        }
    }
    /// The live owner can change when opening the reader from the panel.
    /// Never announce the same UID twice during that handoff.
    pub fn arrival_floor(&self, epoch: u32, highest: u32) -> u32 {
        let Some(service) = &self.service else {
            return 0;
        };
        if epoch == 0 || !self.watching() {
            return 0;
        }
        let mut high = service.announced.lock().unwrap();
        let floor = high.filter(|(v, _)| *v == epoch).map_or(0, |(_, u)| u);
        *high = Some((epoch, highest.max(floor)));
        floor
    }
    pub fn matches_snapshot(&self, a: &Account) -> bool {
        self.service
            .as_ref()
            .is_some_and(|s| *s.account.lock().unwrap() == *a)
    }

    pub(super) fn shared_recv(&self) -> Option<Reply> {
        let service = self.service.as_ref()?;
        // This client owns a sender too. A panic/disconnect must still
        // surface as a closed worker, especially after mutation dispatch.
        loop {
            match self.rx.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(reply) => return Some(reply),
                Err(_) if service.thread.is_finished() => return self.rx.try_recv().ok(),
                Err(_) => {}
            }
        }
    }
}

pub(super) fn same(a: &Option<Arc<Route>>, b: &Option<Arc<Route>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

impl Worker {
    /// The timer keeps only the account service alive. The queued request
    /// contains an opaque receipt, never a future attachment path.
    pub fn submit(
        &self,
        draft: &Draft,
        sent: Option<String>,
        delay: Option<u8>,
        detached: Option<Sender<Reply>>,
    ) -> Option<crate::outbox::Receipt> {
        let service = self.service.as_ref()?.clone();
        let parent = self.route.as_ref()?;
        if !parent.valid() {
            return None;
        }
        let account = service.account.lock().ok()?.clone();
        let ticket = service.local.prepare(&account, draft, sent, delay)?;
        self.launch_ticket(service, parent, ticket, detached)
    }

    pub fn submit_invitation(
        &self,
        response: crate::calendar::Response,
        sent: Option<String>,
        detached: Option<Sender<Reply>>,
    ) -> Option<crate::outbox::Receipt> {
        let service = self.service.as_ref()?.clone();
        let parent = self.route.as_ref()?;
        if !parent.valid() {
            return None;
        }
        let account = service.account.lock().ok()?.clone();
        let ticket = service.local.prepare_invitation(&account, response, sent)?;
        // The outbox owns completion. An invite never closes an unrelated composer.
        let target = match detached {
            Some(tx) => tx,
            None => {
                let (tx, rx) = channel();
                let updates = parent.replies.clone();
                thread::Builder::new()
                    .name("mail invitation result".into())
                    .spawn(move || {
                        for reply in rx {
                            if matches!(reply, Reply::Account(_)) {
                                let _ = updates.send(reply);
                            } else {
                                break;
                            }
                        }
                    })
                    .ok()?;
                tx
            }
        };
        self.launch_ticket(service, parent, ticket, Some(target))
    }

    fn launch_ticket(
        &self,
        service: Arc<Service>,
        parent: &Route,
        ticket: crate::outbox::Receipt,
        detached: Option<Sender<Reply>>,
    ) -> Option<crate::outbox::Receipt> {
        let route = Arc::new(Route {
            replies: detached.unwrap_or_else(|| parent.replies.clone()),
            counts: false,
            alive: AtomicBool::new(true),
            service: Arc::downgrade(&service),
        });
        let pending = ticket.clone();
        thread::Builder::new()
            .name("mail outbox".into())
            .spawn(move || {
                if pending.wait() && route.valid() {
                    let item = QueuedRequest {
                        outgoing: Some((pending.clone(), service.clone())),
                        route: Some(route.clone()),
                        reports: vec![],
                        background: false,
                        request: Request::Send {
                            draft: Draft::default(),
                            sent: None,
                        },
                    };
                    if service.tx.send(Some(item)).is_ok() {
                        service.control.interrupt();
                        return;
                    }
                }
                let _ = route.replies.send(pending.stopped());
            })
            .ok()?;
        Some(ticket)
    }
}

impl Worker {
    pub fn schedule(
        &self,
        draft: &Draft,
        sent: Option<String>,
        due: crate::scheduler::Due,
    ) -> Option<String> {
        let s = self.service.as_ref()?;
        if !self.route.as_ref()?.valid() {
            return None;
        }
        let account = s.account.lock().ok()?.clone();
        s.local.schedule(&account, draft, sent, due)
    }
    pub fn send_scheduled(&self, id: &str, revision: u64) -> Option<()> {
        self.dispatch_schedule(id, revision, None)
    }
    pub(crate) fn dispatch_schedule(
        &self,
        id: &str,
        revision: u64,
        auto: Option<crate::scheduler::Automatic>,
    ) -> Option<()> {
        let s = self.service.as_ref()?;
        let route = self.route.as_ref()?;
        if !route.valid() {
            return None;
        }
        let ticket = s.local.scheduled_ticket(id, revision, auto)?;
        s.tx.send(Some(QueuedRequest {
            outgoing: Some((ticket, s.clone())),
            route: Some(route.clone()),
            reports: vec![],
            background: false,
            request: Request::Send {
                draft: Draft::default(),
                sent: None,
            },
        }))
        .ok()?;
        s.control.interrupt();
        Some(())
    }
}

//! One pending delivery. Only owned storage crosses the mutex, never a JX
//! value, Rc handle, active lease, or callback. Shared by the VM and AOT.
use super::resource::Buffer;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock, Weak};

#[derive(Clone, Debug, Default)]
pub struct Slot(Arc<Endpoint>);

// A cancellation can transiently upgrade a weak reference to the lock, but
// must not extend the lifetime of the receiving endpoint. Its destructor
// publishes any discard before the last strong mailbox link disappears.
#[derive(Debug, Default)]
struct Endpoint {
    mailbox: Arc<Mutex<Mailbox>>,
}

#[derive(Clone, Debug)]
pub struct Ticket(Arc<Receipt>);

#[derive(Debug)]
struct Receipt {
    // A receipt has no right to receive and cannot keep its mailbox alive.
    slot: Weak<Mutex<Mailbox>>,
    outcome: OnceLock<&'static str>,
}

#[derive(Debug, Default)]
struct Mailbox {
    pending: Option<Delivery>,
    disconnected: bool,
}

#[derive(Debug)]
struct Delivery {
    data: Vec<i32>,
    ticket: Ticket,
}

impl Mailbox {
    // All claim paths, including last-endpoint drop, hold the same lock.
    // Publish a disposal result only after releasing the storage.
    fn discard(&mut self, outcome: &'static str) {
        if let Some(Delivery { data, ticket }) = self.pending.take() {
            drop(data);
            ticket.finish(outcome);
        }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.mailbox.lock().unwrap().discard("discarded");
    }
}

impl Slot {
    pub fn submit(&self, source: &Buffer) -> Ticket {
        let ticket = Ticket(Arc::new(Receipt {
            slot: Arc::downgrade(&self.0.mailbox),
            outcome: OnceLock::new(),
        }));
        let mut mailbox = self.0.mailbox.lock().unwrap();
        if mailbox.disconnected {
            ticket.finish("disconnected");
        } else if mailbox.pending.is_some() {
            ticket.finish("full");
        } else {
            // Reserve the slot and the ticket before revoking the sender.
            // Nothing fallible or reentrant remains between detach and publication.
            let receipt = ticket.clone();
            match source.detach() {
                Ok(data) => {
                    mailbox.pending = Some(Delivery {
                        data,
                        ticket: receipt,
                    })
                }
                Err(why) => ticket.finish(why.status()),
            }
        }
        ticket
    }

    pub fn pending(&self) -> bool {
        self.0.mailbox.lock().unwrap().pending.is_some()
    }

    pub fn receive(&self) -> Result<Buffer, &'static str> {
        let mut mailbox = self.0.mailbox.lock().unwrap();
        if mailbox.disconnected {
            return Err("task slot is disconnected");
        }
        let Delivery { data, ticket } = mailbox.pending.take().ok_or("task slot is empty")?;
        let owner = Buffer::open(data);
        ticket.finish("received");
        Ok(owner)
    }

    // Reserve the pending delivery against receive/cancel/shutdown. The
    // launch operation must leave data untouched on failure. No join under
    // this lock: a successful worker owns only the detached vector.
    pub(super) fn launch(
        &self,
        spawn: impl FnOnce(&mut Vec<i32>) -> Result<super::worker::Work, &'static str>,
    ) -> Result<super::worker::Work, &'static str> {
        let mut mailbox = self.0.mailbox.lock().unwrap();
        if mailbox.disconnected {
            return Err("task slot is disconnected");
        }
        let delivery = mailbox.pending.as_mut().ok_or("task slot is empty")?;
        let work = spawn(&mut delivery.data)?;
        mailbox.pending.take().unwrap().ticket.finish("started");
        Ok(work)
    }

    pub fn shutdown(&self) -> bool {
        let mut mailbox = self.0.mailbox.lock().unwrap();
        if mailbox.disconnected {
            return false;
        }
        mailbox.disconnected = true;
        mailbox.discard("discarded");
        true
    }
}

impl Ticket {
    // Only the claimant of the unique Delivery (or a rejected submitter)
    // can finish a receipt. No transition out of a terminal outcome.
    fn finish(&self, outcome: &'static str) {
        self.0.outcome.set(outcome).expect("unique delivery claim");
    }

    pub fn status(&self) -> &'static str {
        self.0.outcome.get().copied().unwrap_or("queued")
    }

    pub fn cancel(&self) -> bool {
        if self.0.outcome.get().is_some() {
            return false;
        }
        let Some(slot) = self.0.slot.upgrade() else {
            return false;
        };
        let mut mailbox = slot.lock().unwrap();
        if !mailbox.pending.as_ref().is_some_and(|d| d.ticket == *self) {
            return false;
        }
        mailbox.discard("cancelled");
        true
    }
}

impl PartialEq for Slot {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl PartialEq for Ticket {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<task slot>")
    }
}
impl fmt::Display for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<ticket>")
    }
}

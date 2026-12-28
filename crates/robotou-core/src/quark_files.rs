//! Nonblocking client-drive requests for built-in panes. Paths and reply
//! objects follow the plugin files/list, files/read and files/write formats.
use serde_json::Value;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};

type Result = std::result::Result<Value, String>;

/// Poll from the pane's tick. Dropping this handle cancels pending work.
pub struct Pending {
    pub rx: mpsc::Receiver<Result>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

/// A single operation handed to the client. Keep file contents out of Debug.
#[derive(Clone)]
pub struct Operation {
    pub method: String,
    pub params: Value,
    pub cancel: Arc<AtomicBool>,
    reply: mpsc::Sender<Result>,
}

impl std::fmt::Debug for Operation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuarkFiles")
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Operation {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cancel, &other.cancel)
    }
}

impl Eq for Operation {}

impl Operation {
    pub fn new(method: &str, params: Value) -> (Self, Pending) {
        let (reply, rx) = mpsc::channel();
        let cancel = Arc::<AtomicBool>::default();
        (
            Self {
                method: method.into(),
                params,
                reply,
                cancel: cancel.clone(),
            },
            Pending { rx, cancel },
        )
    }

    pub fn finish(self, result: Result) {
        let _ = self.reply.send(result);
    }
}

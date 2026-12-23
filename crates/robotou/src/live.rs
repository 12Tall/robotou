//! Two ways to drive a draft editor: a local window, or the project host's daemon.
use serde::{Deserialize, Serialize};

mod browser;
mod hosted;
#[cfg(target_os = "linux")]
mod local;
mod merge;
mod peer;

pub(crate) use hosted::join;
#[cfg(target_os = "linux")]
pub(crate) use local::{connect, Owner};
#[cfg(target_os = "linux")]
pub(crate) use peer::run_peer;

#[cfg(target_os = "linux")]
const MAX_TEXT: usize = 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Request {
    session: String,
    document: Option<u64>,
    epoch: Option<u64>,
    edit: Option<String>,
    // An explicit selection in the hosted browser, never part of local IPC.
    #[serde(skip)]
    open: Option<String>,
    #[serde(skip)]
    cursor: Option<usize>,
}

#[derive(Serialize, Deserialize)]
struct Document {
    id: u64,
    title: String,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Waiting,
    Closed,
    Refused,
    View {
        documents: Vec<Document>,
        id: u64,
        epoch: u64,
        text: Option<String>,
    },
}

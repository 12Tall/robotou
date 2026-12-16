//! A named local session has one writer. Peers edit only the owner's open text
//! buffers; they never restore a SessionFile, acquire terminals or issue commands.
mod peer;

use std::io::{self, Read};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};

use robotou_core::{Ctx, PaneId};
use serde::{Deserialize, Serialize};

use crate::{app::App, live_ipc as ipc, modes::Mode, workspaces};
pub(crate) use peer::run_peer;

// Even a string consisting entirely of JSON-escaped control characters fits a frame.
const MAX_TEXT: usize = 1024 * 1024;
const MAX_PEERS: usize = 4;
const MAX_DOCS: usize = 128;

#[derive(Serialize, Deserialize)]
struct Request {
    session: String,
    document: Option<u64>,
    epoch: Option<u64>,
    edit: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Document {
    id: u64,
    title: String,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    // A client which has not selected a document may follow the initial selection.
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

fn data_dir() -> io::Result<PathBuf> {
    robotou_core::config::data_dir().ok_or(io::ErrorKind::NotFound.into())
}

pub(crate) fn connect(name: &str) -> io::Result<UnixStream> {
    ipc::connect(&data_dir()?, name)
}

// An owner can close a workspace and reacquire the same name in the same
// process. A reconnect must not interpret that workspace's IDs as the old ones.
type Generation = [u8; 16];

struct Peer {
    socket: UnixStream,
    requests: Receiver<Request>,
    replies: SyncSender<Reply>,
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

impl Peer {
    fn start(mut stream: UnixStream, generation: Generation) -> io::Result<Self> {
        let socket = stream.try_clone()?;
        let (tx, requests) = mpsc::sync_channel(1);
        let (replies, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("session-peer".into())
            .spawn(move || {
                if ipc::send(&mut stream, &generation).is_err() {
                    return;
                }
                while let Ok(request) = ipc::recv(&mut stream) {
                    if tx.send(request).is_err() {
                        break;
                    }
                    let Ok(reply) = rx.recv() else { break };
                    if ipc::send(&mut stream, &reply).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            socket,
            requests,
            replies,
        })
    }
}

#[derive(Default)]
pub(crate) struct Owner {
    session: Option<String>,
    generation: Generation,
    listener: Option<UnixListener>,
    peers: Vec<Peer>,
}

impl Owner {
    /// Called on the UI thread. All wire I/O is done on workers, with at most
    /// one request per peer per tick. Only the live, locked workspace can reply.
    pub(crate) fn tick(&mut self, app: &mut App) -> bool {
        let name = &app.session_name;
        if !app.persist
            || app.remote.workspace.is_some()
            || app.remote.opening_outstanding()
            || workspaces::is_folder_session(name)
            || !app
                .session_lock
                .as_ref()
                .is_some_and(|lock| lock.owns(name))
        {
            *self = Self::default();
            return false;
        }
        if self.session.as_ref() != Some(name) {
            self.peers.clear();
            self.listener = None;
            self.session = Some(name.clone());
            match data_dir().and_then(|dir| {
                std::fs::File::open("/dev/urandom")?.read_exact(&mut self.generation)?;
                ipc::listen(&dir, name)
            }) {
                Ok(listener) => self.listener = Some(listener),
                Err(err) => tracing::warn!("live session unavailable: {err}"),
            }
        }
        let Some(listener) = &self.listener else {
            return false;
        };
        if self.peers.len() < MAX_PEERS {
            if let Ok(peer) = ipc::accept(listener).and_then(|s| Peer::start(s, self.generation)) {
                self.peers.push(peer);
            }
        }
        let mut changed = false;
        self.peers.retain(|peer| match peer.requests.try_recv() {
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => false,
            Ok(req) if req.session.eq_ignore_ascii_case(&app.session_name) => {
                let reply = respond(app, req, &mut changed);
                peer.replies.try_send(reply).is_ok()
            }
            Ok(_) => false,
        });
        changed
    }
}

struct Open {
    pane: PaneId,
    path: PathBuf,
    id: u64,
    epoch: u64,
}

fn documents(app: &App) -> Vec<Open> {
    let mut docs = Vec::new();
    let mut counts = std::collections::HashMap::new();
    for (pane, editor) in &app.panes {
        for (path, id, epoch, size) in editor.peer_documents() {
            *counts.entry(path.clone()).or_insert(0usize) += 1;
            if size <= MAX_TEXT {
                docs.push(Open {
                    pane: *pane,
                    path,
                    id,
                    epoch,
                });
            }
        }
    }
    docs.retain(|d| counts[&d.path] == 1);
    docs.sort_by_key(|d| d.id);
    docs.truncate(MAX_DOCS);
    docs
}

fn respond(app: &mut App, request: Request, changed: &mut bool) -> Reply {
    let docs = documents(app);
    let selected = if let Some(id) = request.document {
        let Some(doc) = docs.iter().find(|d| d.id == id) else {
            return Reply::Closed;
        };
        doc
    } else {
        let active = app
            .last_editor
            .and_then(|p| app.panes.get(&p)?.active_file());
        let Some(doc) = docs
            .iter()
            .find(|d| active.as_ref().is_some_and(|(p, _)| *p == d.path))
            .or_else(|| docs.first())
        else {
            return Reply::Waiting;
        };
        doc
    };
    let Open {
        pane,
        path,
        id,
        epoch,
    } = selected;
    let current = request.document == Some(*id) && request.epoch == Some(*epoch);
    let mut epoch = *epoch;
    if let Some(text) = request.edit.filter(|_| current) {
        // Don't allow a late peer edit to invalidate a quit/switch confirmation.
        if text.len() > MAX_TEXT
            || !matches!(app.mode, Mode::Normal)
            || app.replace_is_applying()
            || app.switch_to.is_some()
        {
            return Reply::Refused;
        }
        let mut ctx = Ctx::new();
        let editor = app.panes.get_mut(pane).unwrap();
        let Some(Ok(applied)) = editor.apply_peer_text(path, epoch, &text, &mut ctx) else {
            return Reply::Refused;
        };
        let Some((_, _, updated, _)) = editor.peer_documents().into_iter().find(|d| d.1 == *id)
        else {
            return Reply::Refused;
        };
        epoch = updated;
        *changed |= applied;
        app.changed |= applied;
        app.process_pane_requests(*pane, ctx.take_requests());
    }
    let text = if current {
        None
    } else {
        let Some(text) = app.panes[pane].peer_text(*id) else {
            return Reply::Closed;
        };
        Some(text)
    };
    let root = app.files_root();
    let documents = docs
        .iter()
        .map(|d| Document {
            id: d.id,
            title: d
                .path
                .strip_prefix(&root)
                .unwrap_or(&d.path)
                .to_string_lossy()
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect(),
        })
        .collect();
    Reply::View {
        documents,
        id: *id,
        epoch,
        text,
    }
}

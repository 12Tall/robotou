use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::time::Duration;

use serde::Serialize;

use super::session::{DocumentIdentity, SessionContext};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct OperationId(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppCommand {
    Snapshot,
    State,
    Apply {
        expected_epoch: u64,
        text: String,
    },
    Save {
        expected_epoch: u64,
    },
    ResolveConflict {
        expected_epoch: u64,
        decision: u64,
        observed_version: String,
        action: String,
    },
    Refresh {
        preview_generation: u64,
    },
    SessionClosed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentKind {
    Markdown,
    Html,
    Pdf,
    Image,
    Audio,
    Video,
    Unsupported,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ResourceReport {
    pub allowed: usize,
    pub blocked: usize,
    pub details: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DocumentModel {
    pub epoch: u64,
    pub preview_generation: u64,
    pub kind: DocumentKind,
    pub title: String,
    pub display_path: String,
    pub workspace: String,
    pub location: String,
    pub text: Option<String>,
    pub preview_url: Option<String>,
    pub dirty: bool,
    pub save_state: String,
    pub local_saved_epoch: Option<u64>,
    pub host_confirmed_epoch: Option<u64>,
    pub resources: ResourceReport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApplyResult {
    pub accepted: bool,
    pub current_epoch: u64,
    pub current_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SaveConflict {
    pub id: String,
    pub path: String,
    #[serde(rename = "observedVersion")]
    pub observed_version: String,
    #[serde(rename = "observedVersionLabel")]
    pub observed_version_label: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SaveResult {
    pub state: String,
    pub epoch: u64,
    pub message: Option<String>,
    pub outcome_unknown: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<SaveConflict>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppReply {
    Document(DocumentModel),
    Applied(ApplyResult),
    ApplyRefused { message: String, retryable: bool },
    Saved(SaveResult),
    Closed,
    Rejected { message: String },
}

pub struct AppRequest {
    pub context: SessionContext,
    pub identity: DocumentIdentity,
    pub operation: Option<OperationId>,
    pub command: AppCommand,
    response: SyncSender<AppReply>,
}

impl AppRequest {
    pub fn respond(self, reply: AppReply) -> Result<(), Box<AppReply>> {
        self.response.send(reply).map_err(|error| Box::new(error.0))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchError {
    Busy,
    AppDisconnected,
    TimedOut,
}

#[derive(Clone)]
pub struct AppClient {
    sender: SyncSender<AppRequest>,
}

pub struct AppEndpoint {
    receiver: Receiver<AppRequest>,
}

pub fn channel(capacity: usize) -> (AppClient, AppEndpoint) {
    let (sender, receiver) = mpsc::sync_channel(capacity.max(1));
    (AppClient { sender }, AppEndpoint { receiver })
}

impl AppClient {
    pub(crate) fn begin_dispatch(
        &self,
        context: SessionContext,
        identity: DocumentIdentity,
        operation: Option<OperationId>,
        command: AppCommand,
    ) -> Result<Receiver<AppReply>, DispatchError> {
        let (response, reply) = mpsc::sync_channel(1);
        let request = AppRequest {
            context,
            identity,
            operation,
            command,
            response,
        };
        match self.sender.try_send(request) {
            Ok(()) => Ok(reply),
            Err(TrySendError::Full(_)) => Err(DispatchError::Busy),
            Err(TrySendError::Disconnected(_)) => Err(DispatchError::AppDisconnected),
        }
    }

    pub fn dispatch(
        &self,
        context: SessionContext,
        identity: DocumentIdentity,
        operation: Option<OperationId>,
        command: AppCommand,
        timeout: Duration,
    ) -> Result<AppReply, DispatchError> {
        let reply = self.begin_dispatch(context, identity, operation, command)?;
        reply.recv_timeout(timeout).map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => DispatchError::TimedOut,
            mpsc::RecvTimeoutError::Disconnected => DispatchError::AppDisconnected,
        })
    }

    pub fn notify_closed(&self, context: SessionContext, identity: DocumentIdentity) {
        let (response, _reply) = mpsc::sync_channel(1);
        let _ = self.sender.try_send(AppRequest {
            context,
            identity,
            operation: None,
            command: AppCommand::SessionClosed,
            response,
        });
    }
}

impl AppEndpoint {
    pub fn try_recv(&self) -> Result<AppRequest, TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<AppRequest, mpsc::RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use robotou_core::{DocumentGeneration, DocumentId, DocumentRef};

    use super::*;
    use crate::file_web::session::{SessionId, WorkspaceGeneration};

    fn context() -> (SessionContext, DocumentIdentity) {
        let identity = DocumentIdentity {
            document: DocumentRef {
                id: DocumentId(3),
                generation: DocumentGeneration(4),
            },
            workspace: WorkspaceGeneration(5),
        };
        (
            SessionContext {
                session: SessionId(2),
                identity,
            },
            identity,
        )
    }

    #[test]
    fn bounded_channel_carries_typed_requests_and_replies() {
        let (client, endpoint) = channel(2);
        let (context, identity) = context();
        let worker = thread::spawn(move || {
            let request = endpoint.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(request.context, context);
            assert_eq!(request.identity, identity);
            assert!(matches!(request.command, AppCommand::Snapshot));
            request
                .respond(AppReply::Applied(ApplyResult {
                    accepted: true,
                    current_epoch: 8,
                    current_text: None,
                }))
                .unwrap();
        });
        assert!(matches!(
            client.dispatch(
                context,
                identity,
                None,
                AppCommand::Snapshot,
                Duration::from_secs(1)
            ),
            Ok(AppReply::Applied(ApplyResult {
                accepted: true,
                current_epoch: 8,
                ..
            }))
        ));
        worker.join().unwrap();
    }

    #[test]
    fn timeout_does_not_retry_or_turn_into_success() {
        let (client, endpoint) = channel(1);
        let (context, identity) = context();
        let worker = thread::spawn(move || {
            let request = endpoint.recv_timeout(Duration::from_secs(1)).unwrap();
            thread::sleep(Duration::from_millis(40));
            assert!(request.respond(AppReply::Closed).is_err());
            assert!(matches!(endpoint.try_recv(), Err(TryRecvError::Empty)));
        });
        assert_eq!(
            client.dispatch(
                context,
                identity,
                Some(OperationId("save-1".into())),
                AppCommand::Save { expected_epoch: 1 },
                Duration::from_millis(10)
            ),
            Err(DispatchError::TimedOut)
        );
        worker.join().unwrap();
    }
}

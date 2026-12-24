//! Mail for robotou's mail tab: accounts and their secrets in a sealed vault, IMAP to read,
//! SMTP to send, OAuth2 sign-in for Microsoft and Google, and messages read and written as text.
//! Like the OTP tab, mail belongs to the user, not to a workspace: the same on every host.
//!
//! The network work runs on a [`worker::Worker`] thread per account, so the screen never waits.

pub mod account;
pub mod calendar;
pub mod compose;
pub mod contacts;
mod http_policy;
pub mod imap;
pub mod junk;
pub mod message;
pub mod net;
pub mod oauth;
pub mod offline;
pub mod operation;
pub mod outbox;
pub mod page;
pub mod rules;
pub mod scheduler;
pub mod smtp;
pub mod sync;
pub mod templates;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod thread;
pub mod unsubscribe;
pub mod vault;
pub mod worker;

use zeroize::Zeroizing;

pub use account::{Account, Auth};
pub use compose::{AttachmentData, ComposeError, Draft};
pub use message::{
    diff_new_unread, matches_summary, Message, MessagePreview, PreviewState, SearchFilter, Summary,
};
pub use operation::{
    CancelReason, Cancelled, CommandReceipt, Completion, MailboxStamp, MutationContext,
    OperationOutcome, OperationTicket, ProtocolProof, ProvenResult, RelatedOutcome, RequestStamp,
    ServiceStamp, StepKind, StepReceipt, TerminalResponder,
};
pub use thread::{group_threads, ThreadGroup};
pub use vault::{OwnerCommitCapability, PreparedCommit, PreparedVault, Vault, VaultError};
pub use worker::{Reply, Request, Worker};

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum MailError {
    /// Could not reach the server, or the connection broke.
    #[error("{0}")]
    Io(String),
    /// The server refused the password or token.
    #[error("sign-in refused: {0}")]
    SignIn(String),
    #[error("IMAP: {0}")]
    Imap(String),
    /// A mutating IMAP command was dispatched, but no definitive completion or refusal arrived.
    #[error("IMAP: {0}")]
    ImapOutcomeUncertain(String),
    /// An earlier step in a compound IMAP mutation was acknowledged before a later step failed.
    #[error("IMAP mutation partially completed: {0}")]
    ImapMutationPartiallyCompleted(String),
    #[error("the mailbox changed; refresh it and try again")]
    MailboxChanged,
    #[error("SMTP: {0}")]
    Smtp(String),
    /// A mutation may have completed, but its acknowledgement was lost. It must not be retried
    /// automatically because doing so could apply it twice.
    #[error("the {operation} outcome is unknown: {detail}")]
    UnknownOutcome {
        operation: &'static str,
        detail: String,
    },
    #[error("{0}")]
    OAuth(String),
    #[error("{0}")]
    Compose(ComposeError),
}

impl MailError {
    pub(crate) fn unknown_outcome(operation: &'static str, error: impl std::fmt::Display) -> Self {
        Self::UnknownOutcome {
            operation,
            detail: error.to_string(),
        }
    }

    /// Whether a new connection may help: the old one broke or timed out.
    pub fn is_connection(&self) -> bool {
        matches!(self, MailError::Io(_) | MailError::ImapOutcomeUncertain(_))
    }

    pub fn is_unknown_outcome(&self) -> bool {
        matches!(self, MailError::UnknownOutcome { .. })
    }
}

/// What a server is signed in with.
pub enum Credentials {
    Password {
        user: String,
        password: Zeroizing<String>,
    },
    Token {
        user: String,
        token: Zeroizing<String>,
    },
}

/// The credentials of `account`, refreshing its OAuth2 access token when it has run out.
/// Returns whether `account` changed (a new token to keep in the vault).
pub fn credentials(account: &mut Account) -> Result<(Credentials, bool), MailError> {
    let user = account.login.clone();
    match &mut account.auth {
        Auth::Password { password } => Ok((
            Credentials::Password {
                user,
                password: password.clone(),
            },
            false,
        )),
        Auth::OAuth2 {
            provider,
            client_id,
            client_secret,
            refresh_token,
            access_token,
            expires_at,
        } => {
            let mut changed = false;
            if access_token.is_empty() || *expires_at <= oauth::now() {
                let client = oauth::Client::new(
                    *provider,
                    client_id,
                    client_secret.as_deref().map(String::as_str),
                );
                let tokens = oauth::refresh(&client, refresh_token)
                    .map_err(|e| MailError::OAuth(e.to_string()))?;
                *access_token = tokens.access;
                *expires_at = tokens.expires_at;
                if let Some(new) = tokens.refresh {
                    *refresh_token = new;
                }
                changed = true;
            }
            Ok((
                Credentials::Token {
                    user,
                    token: access_token.clone(),
                },
                changed,
            ))
        }
    }
}

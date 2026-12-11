//! Contracts for editing a document through a separately hosted web preview.
//!
//! The browser-facing service maps its own capabilities to these opaque identifiers. This module
//! deliberately contains no URL, HTTP route, filesystem path, or command string.

use serde::{Deserialize, Serialize};

/// An app-issued document identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DocumentId(pub u64);

/// The generation in which a [`DocumentId`] is valid.
///
/// Closing and reopening a document, or replacing its owning workspace, issues a new generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DocumentGeneration(pub u64);

/// A stable reference to one open document, without exposing its filesystem location.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DocumentRef {
    pub id: DocumentId,
    pub generation: DocumentGeneration,
}

/// A monotonic edit epoch. It advances for every accepted edit, including edits later undone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EditEpoch(pub u64);

/// Identifies one mutation so its acknowledgement can be deduplicated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EditOperationId(pub u64);

/// The authoritative editor text at one epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentSnapshot {
    pub document: DocumentRef,
    pub epoch: EditEpoch,
    pub text: String,
    /// True when the owning editor buffer differs from its last durable save.
    pub dirty: bool,
}

/// A staged browser edit. Applying it changes the editor buffer but does not save it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentApply {
    pub document: DocumentRef,
    pub expected_epoch: EditEpoch,
    pub operation: EditOperationId,
    pub text: String,
}

/// Result of applying staged text to an editor buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentApplyResult {
    /// The text became the authoritative dirty buffer text.
    Applied(DocumentSnapshot),
    /// Another editor action advanced the epoch. The submitted browser draft was not applied.
    Stale { current: DocumentSnapshot },
    /// The editor definitely refused the edit without changing text, undo history, or LSP state.
    Refused { message: String, retryable: bool },
    /// The identifier or generation is no longer open.
    Closed,
}

/// Saves a specific document at a specific accepted epoch, independent of pane focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentSave {
    pub document: DocumentRef,
    pub expected_epoch: EditEpoch,
    pub operation: EditOperationId,
}

/// Opaque, one-document authorization to overwrite the exact destination version shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OverwriteDecisionId(pub u64);

/// Applies one previously issued, version-bound overwrite decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentOverwrite {
    pub document: DocumentRef,
    pub expected_epoch: EditEpoch,
    pub operation: EditOperationId,
    pub decision: OverwriteDecisionId,
}

/// Where a successful save has been durably acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveLocation {
    /// A local workspace file, or the local cache of a remote document, was saved.
    Local,
    /// The remote host acknowledged the version-checked write. Its local cache was saved too.
    Host,
}

/// The stage at which a save failed or acquired an unknown outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveStage {
    Local,
    Host,
}

/// Result of explicitly saving an accepted editor epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentSaveResult {
    /// The named location acknowledged the save.
    Saved {
        epoch: EditEpoch,
        location: SaveLocation,
    },
    /// The local remote-workspace copy and recovery journal are durable, but the host has not
    /// acknowledged this epoch. This must not be presented as "saved on host".
    SavedLocalHostPending { epoch: EditEpoch, message: String },
    /// The document changed after the caller's snapshot; no save was attempted.
    Stale {
        expected: EditEpoch,
        actual: EditEpoch,
    },
    /// The destination changed since the baseline shown to the user.
    Conflict {
        epoch: EditEpoch,
        stage: SaveStage,
        message: String,
        decision: OverwriteDecisionId,
        observed_version: String,
    },
    /// A definite I/O failure occurred. This is distinct from a stale editor epoch.
    IoFailure {
        epoch: EditEpoch,
        stage: SaveStage,
        message: String,
    },
    /// Dispatch may have committed, but acknowledgement was lost. Callers must reconcile rather
    /// than retrying blindly or reporting success.
    OutcomeUnknown {
        epoch: EditEpoch,
        stage: SaveStage,
        message: String,
    },
    /// The identifier or generation is no longer open.
    Closed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_contract_distinguishes_local_host_stale_io_and_unknown() {
        let epoch = EditEpoch(7);
        let cases = [
            DocumentSaveResult::Saved {
                epoch,
                location: SaveLocation::Local,
            },
            DocumentSaveResult::Saved {
                epoch,
                location: SaveLocation::Host,
            },
            DocumentSaveResult::Stale {
                expected: epoch,
                actual: EditEpoch(8),
            },
            DocumentSaveResult::IoFailure {
                epoch,
                stage: SaveStage::Local,
                message: "permission denied".into(),
            },
            DocumentSaveResult::OutcomeUnknown {
                epoch,
                stage: SaveStage::Host,
                message: "reply lost".into(),
            },
        ];

        assert!(matches!(
            cases[0],
            DocumentSaveResult::Saved {
                location: SaveLocation::Local,
                ..
            }
        ));
        assert!(matches!(
            cases[1],
            DocumentSaveResult::Saved {
                location: SaveLocation::Host,
                ..
            }
        ));
        assert!(matches!(cases[2], DocumentSaveResult::Stale { .. }));
        assert!(matches!(cases[3], DocumentSaveResult::IoFailure { .. }));
        assert!(matches!(
            cases[4],
            DocumentSaveResult::OutcomeUnknown { .. }
        ));
    }

    #[test]
    fn apply_contract_preserves_a_stale_browser_draft_outside_the_result() {
        let document = DocumentRef {
            id: DocumentId(1),
            generation: DocumentGeneration(3),
        };
        let current = DocumentSnapshot {
            document,
            epoch: EditEpoch(6),
            text: "editor text".into(),
            dirty: true,
        };
        let result = DocumentApplyResult::Stale {
            current: current.clone(),
        };
        assert_eq!(result, DocumentApplyResult::Stale { current });
    }
}

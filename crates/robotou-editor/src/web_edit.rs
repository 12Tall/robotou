//! Staged MD/HTML editor updates and explicit save-by-document operations.
//!
//! A web preview receives an opaque [`DocumentRef`] for one already-open buffer. The reference
//! follows that buffer when tabs are reordered or focus changes, and becomes closed when the
//! buffer is removed. Browser edits use the normal buffer edit, undo and LSP paths but never save
//! implicitly.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use robotou_core::web_edit::{
    DocumentApply, DocumentApplyResult, DocumentGeneration, DocumentId, DocumentRef, DocumentSave,
    DocumentSaveResult, DocumentSnapshot, EditEpoch, EditOperationId, SaveLocation, SaveStage,
};
use robotou_core::{Ctx, DocSync};

use crate::buffer::{self, ObservedTarget, SaveError, MAX_FILE_BYTES};
use crate::EditorPane;

/// Why a path cannot be exposed as one authoritative web-edit document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenWebDocumentError {
    /// No open buffer has this path.
    Closed,
    /// More than one buffer resolves to the path. The caller must reconcile them explicitly.
    ReconciliationRequired { buffers: usize, texts_diverge: bool },
    /// The app-issued reference already names another open buffer.
    DocumentAlreadyBound,
}

/// A rejection specific to the editor seam. These distinctions are intentionally retained even
/// though the older generic `Pane` contract can represent only applied, stale or closed updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebApplyResult {
    Applied(DocumentSnapshot),
    Stale { current: DocumentSnapshot },
    Closed,
    ReadOnly,
    Busy,
    NotUtf8,
    TooLarge { limit: u64 },
}

/// Opaque authorization for one overwrite of the exact destination version shown to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OverwriteDecisionId(u64);

impl From<OverwriteDecisionId> for robotou_core::web_edit::OverwriteDecisionId {
    fn from(value: OverwriteDecisionId) -> Self {
        Self(value.0)
    }
}

impl From<robotou_core::web_edit::OverwriteDecisionId> for OverwriteDecisionId {
    fn from(value: robotou_core::web_edit::OverwriteDecisionId) -> Self {
        Self(value.0)
    }
}

/// Conflict information returned by an explicit document save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSaveConflict {
    pub epoch: EditEpoch,
    pub message: String,
    pub decision: OverwriteDecisionId,
    pub observed_version: String,
}

/// Result of saving a pinned web document or applying its separately acknowledged overwrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSaveResult {
    Saved {
        epoch: EditEpoch,
    },
    Stale {
        expected: EditEpoch,
        actual: EditEpoch,
    },
    Conflict(WebSaveConflict),
    IoFailure {
        epoch: EditEpoch,
        message: String,
    },
    Closed,
    ReadOnly,
}

/// A separately identified overwrite acknowledgement. It is valid only for the document, epoch
/// and destination version attached to the conflict that produced `decision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebOverwrite {
    pub document: DocumentRef,
    pub expected_epoch: EditEpoch,
    pub operation: EditOperationId,
    pub decision: OverwriteDecisionId,
}

#[derive(Debug, Clone)]
struct PendingOverwrite {
    document: DocumentRef,
    buffer_id: u64,
    path: PathBuf,
    epoch: EditEpoch,
    observed: ObservedTarget,
}

#[derive(Debug, Clone)]
struct CachedApply {
    document: DocumentRef,
    expected_epoch: EditEpoch,
    result: WebApplyResult,
}

#[derive(Debug, Clone)]
struct CachedSave {
    document: DocumentRef,
    epoch: EditEpoch,
    result: WebSaveResult,
}

impl CachedApply {
    fn retained_bytes(&self) -> usize {
        match &self.result {
            WebApplyResult::Applied(snapshot) => snapshot.text.len(),
            WebApplyResult::Stale { current } => current.text.len(),
            WebApplyResult::Closed
            | WebApplyResult::ReadOnly
            | WebApplyResult::Busy
            | WebApplyResult::NotUtf8 => 0,
            WebApplyResult::TooLarge { .. } => 0,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct WebEditState {
    next_document: u64,
    next_decision: u64,
    documents: HashMap<DocumentRef, u64>,
    decisions: HashMap<OverwriteDecisionId, PendingOverwrite>,
    applies: HashMap<EditOperationId, CachedApply>,
    apply_order: VecDeque<EditOperationId>,
    apply_bytes: usize,
    saves: HashMap<EditOperationId, CachedSave>,
    save_order: VecDeque<EditOperationId>,
}

impl WebEditState {
    pub(super) fn has_bindings(&self) -> bool {
        !self.documents.is_empty() || !self.decisions.is_empty()
    }

    fn issue_document(&mut self, buffer_id: u64) -> DocumentRef {
        self.next_document = self.next_document.wrapping_add(1).max(1);
        let document = DocumentRef {
            id: DocumentId(self.next_document),
            generation: DocumentGeneration(buffer_id),
        };
        self.documents.insert(document, buffer_id);
        document
    }

    fn bind_document(&mut self, document: DocumentRef, buffer_id: u64) -> bool {
        match self.documents.get(&document) {
            Some(existing) => *existing == buffer_id,
            None => {
                self.documents.insert(document, buffer_id);
                true
            }
        }
    }

    fn buffer_id(&self, document: DocumentRef) -> Option<u64> {
        self.documents.get(&document).copied()
    }

    fn cache_apply(&mut self, operation: EditOperationId, cached: CachedApply) {
        const ENTRY_LIMIT: usize = 256;
        const BYTE_LIMIT: usize = 32 * 1024 * 1024;
        let retained = cached.retained_bytes();
        if retained > BYTE_LIMIT {
            return;
        }
        if let Some(previous) = self.applies.insert(operation, cached) {
            self.apply_bytes = self.apply_bytes.saturating_sub(previous.retained_bytes());
        } else {
            self.apply_order.push_back(operation);
        }
        self.apply_bytes = self.apply_bytes.saturating_add(retained);
        while self.apply_order.len() > ENTRY_LIMIT || self.apply_bytes > BYTE_LIMIT {
            if let Some(oldest) = self.apply_order.pop_front() {
                if let Some(removed) = self.applies.remove(&oldest) {
                    self.apply_bytes = self.apply_bytes.saturating_sub(removed.retained_bytes());
                }
            }
        }
    }

    fn cache_save(&mut self, operation: EditOperationId, cached: CachedSave) {
        const LIMIT: usize = 256;
        if self.saves.insert(operation, cached).is_none() {
            self.save_order.push_back(operation);
        }
        while self.save_order.len() > LIMIT {
            if let Some(oldest) = self.save_order.pop_front() {
                self.saves.remove(&oldest);
            }
        }
    }

    fn issue_decision(&mut self, pending: PendingOverwrite) -> OverwriteDecisionId {
        const LIMIT: usize = 256;
        self.next_decision = self.next_decision.wrapping_add(1).max(1);
        let id = OverwriteDecisionId(self.next_decision);
        if self.decisions.len() >= LIMIT {
            if let Some(oldest) = self
                .decisions
                .keys()
                .min_by_key(|decision| decision.0)
                .copied()
            {
                self.decisions.remove(&oldest);
            }
        }
        self.decisions.insert(id, pending);
        id
    }
}

impl EditorPane {
    fn prune_web_edit_state(&mut self) {
        let open: HashSet<u64> = self
            .buffers
            .iter()
            .map(|buffer| buffer.identity())
            .collect();
        self.web_edit
            .documents
            .retain(|_, buffer_id| open.contains(buffer_id));
        let documents: HashSet<DocumentRef> = self.web_edit.documents.keys().copied().collect();
        self.web_edit
            .decisions
            .retain(|_, pending| documents.contains(&pending.document));
        self.web_edit
            .applies
            .retain(|_, cached| documents.contains(&cached.document));
        self.web_edit.apply_bytes = self
            .web_edit
            .applies
            .values()
            .map(CachedApply::retained_bytes)
            .sum();
        self.web_edit
            .saves
            .retain(|_, cached| documents.contains(&cached.document));
        self.web_edit
            .apply_order
            .retain(|operation| self.web_edit.applies.contains_key(operation));
        self.web_edit
            .save_order
            .retain(|operation| self.web_edit.saves.contains_key(operation));
    }

    /// Pins the unique open buffer for `path` and returns its authoritative dirty snapshot.
    pub fn open_web_document(
        &mut self,
        path: &Path,
    ) -> Result<DocumentSnapshot, OpenWebDocumentError> {
        self.prune_web_edit_state();
        let index = self.unique_web_buffer_index(path)?;
        let buffer_id = self.buffers[index].identity();
        let document = self.web_edit.issue_document(buffer_id);
        Ok(self.snapshot_for_index(document, index))
    }

    /// Binds an app-issued reference to the unique open buffer for `path`.
    pub fn bind_web_document(
        &mut self,
        document: DocumentRef,
        path: &Path,
    ) -> Result<DocumentSnapshot, OpenWebDocumentError> {
        self.prune_web_edit_state();
        let index = self.unique_web_buffer_index(path)?;
        let buffer_id = self.buffers[index].identity();
        if !self.web_edit.bind_document(document, buffer_id) {
            return Err(OpenWebDocumentError::DocumentAlreadyBound);
        }
        Ok(self.snapshot_for_index(document, index))
    }

    /// Revokes one web binding and all replay/overwrite state attached to it while leaving the
    /// editor buffer open.
    pub fn revoke_web_document(&mut self, document: DocumentRef) {
        self.web_edit.documents.remove(&document);
        self.web_edit
            .decisions
            .retain(|_, pending| pending.document != document);
        self.web_edit
            .applies
            .retain(|_, cached| cached.document != document);
        self.web_edit
            .saves
            .retain(|_, cached| cached.document != document);
        self.web_edit
            .apply_order
            .retain(|operation| self.web_edit.applies.contains_key(operation));
        self.web_edit
            .save_order
            .retain(|operation| self.web_edit.saves.contains_key(operation));
        self.web_edit.apply_bytes = self
            .web_edit
            .applies
            .values()
            .map(CachedApply::retained_bytes)
            .sum();
    }

    /// Checks binding liveness without materializing the buffer text.
    pub fn web_document_is_open(&self, document: DocumentRef) -> bool {
        self.web_buffer_index(document).is_some()
    }

    /// Returns the current snapshot when the pinned buffer is still open.
    pub fn web_snapshot(&self, document: DocumentRef) -> Option<DocumentSnapshot> {
        let index = self.web_buffer_index(document)?;
        Some(self.snapshot_for_index(document, index))
    }

    /// Applies UTF-8 bytes at the expected monotonic epoch without writing the file.
    pub fn apply_web_text(
        &mut self,
        document: DocumentRef,
        expected_epoch: EditEpoch,
        operation: EditOperationId,
        text: &[u8],
        ctx: &mut Ctx,
    ) -> WebApplyResult {
        self.prune_web_edit_state();
        if let Some(cached) = self.web_edit.applies.get(&operation) {
            if cached.document == document && cached.expected_epoch == expected_epoch {
                return cached.result.clone();
            }
            return WebApplyResult::Closed;
        }
        let result = self.apply_web_text_uncached(document, expected_epoch, text, ctx);
        if !matches!(result, WebApplyResult::Closed | WebApplyResult::Busy) {
            self.web_edit.cache_apply(
                operation,
                CachedApply {
                    document,
                    expected_epoch,
                    result: result.clone(),
                },
            );
        }
        result
    }

    fn apply_web_text_uncached(
        &mut self,
        document: DocumentRef,
        expected_epoch: EditEpoch,
        text: &[u8],
        ctx: &mut Ctx,
    ) -> WebApplyResult {
        if text.len() as u64 > MAX_FILE_BYTES {
            return WebApplyResult::TooLarge {
                limit: MAX_FILE_BYTES,
            };
        }
        let Ok(text) = std::str::from_utf8(text) else {
            return WebApplyResult::NotUtf8;
        };
        let Some(index) = self.web_buffer_index(document) else {
            return WebApplyResult::Closed;
        };
        if self.buffers[index].read_only {
            return WebApplyResult::ReadOnly;
        }
        let actual = EditEpoch(self.buffers[index].edit_epoch());
        if actual != expected_epoch {
            return WebApplyResult::Stale {
                current: self.snapshot_for_index(document, index),
            };
        }
        if self.buffers[index].rope == text {
            return WebApplyResult::Applied(self.snapshot_for_index(document, index));
        }
        if self.buffers[index].replace_text(text).is_err() {
            ctx.notify(robotou_core::t!(
                "file publication is finishing; try editing again"
            ));
            return WebApplyResult::Busy;
        }
        self.flush_lsp(ctx);
        WebApplyResult::Applied(self.snapshot_for_index(document, index))
    }

    /// Saves a specific accepted epoch, regardless of which editor tab is focused.
    pub fn save_web_text(&mut self, save: DocumentSave, ctx: &mut Ctx) -> WebSaveResult {
        self.prune_web_edit_state();
        if let Some(cached) = self.web_edit.saves.get(&save.operation) {
            if cached.document == save.document && cached.epoch == save.expected_epoch {
                return cached.result.clone();
            }
            return WebSaveResult::Closed;
        }
        let result = self.save_web_text_uncached(save.document, save.expected_epoch, None, ctx);
        if !matches!(result, WebSaveResult::Closed) {
            self.web_edit.cache_save(
                save.operation,
                CachedSave {
                    document: save.document,
                    epoch: save.expected_epoch,
                    result: result.clone(),
                },
            );
        }
        result
    }

    /// Applies an overwrite decision only while the destination is still the shown version.
    pub fn overwrite_web_text(&mut self, overwrite: WebOverwrite, ctx: &mut Ctx) -> WebSaveResult {
        self.prune_web_edit_state();
        if let Some(cached) = self.web_edit.saves.get(&overwrite.operation) {
            if cached.document == overwrite.document && cached.epoch == overwrite.expected_epoch {
                return cached.result.clone();
            }
            return WebSaveResult::Closed;
        }
        let Some(pending) = self.web_edit.decisions.remove(&overwrite.decision) else {
            return WebSaveResult::Closed;
        };
        if pending.document != overwrite.document
            || pending.epoch != overwrite.expected_epoch
            || self.web_edit.buffer_id(overwrite.document) != Some(pending.buffer_id)
            || self
                .web_buffer_index(overwrite.document)
                .and_then(|index| self.buffers[index].path.as_ref())
                != Some(&pending.path)
        {
            return WebSaveResult::Closed;
        }
        let result = self.save_web_text_uncached(
            overwrite.document,
            overwrite.expected_epoch,
            Some(pending.observed),
            ctx,
        );
        if !matches!(result, WebSaveResult::Closed) {
            self.web_edit.cache_save(
                overwrite.operation,
                CachedSave {
                    document: overwrite.document,
                    epoch: overwrite.expected_epoch,
                    result: result.clone(),
                },
            );
        }
        result
    }

    fn save_web_text_uncached(
        &mut self,
        document: DocumentRef,
        expected_epoch: EditEpoch,
        observed: Option<ObservedTarget>,
        ctx: &mut Ctx,
    ) -> WebSaveResult {
        let Some(index) = self.web_buffer_index(document) else {
            return WebSaveResult::Closed;
        };
        if self.buffers[index].read_only {
            return WebSaveResult::ReadOnly;
        }
        let actual = EditEpoch(self.buffers[index].edit_epoch());
        if actual != expected_epoch {
            return WebSaveResult::Stale {
                expected: expected_epoch,
                actual,
            };
        }
        let Some(path) = self.buffers[index].path.clone() else {
            return WebSaveResult::IoFailure {
                epoch: actual,
                message: "untitled buffer has no file name".into(),
            };
        };

        // Match the focused-editor save path: language servers first see all accepted changes.
        self.flush_lsp(ctx);
        let saved = match observed {
            Some(version) => self.buffers[index].save_over_observed(version),
            None => self.buffers[index].save(false),
        };
        match saved {
            Ok(()) => {
                if self.buffers[index].lsp_opened() {
                    ctx.lsp_sync(DocSync::Save { path: path.clone() });
                }
                ctx.file_saved(path.clone());
                self.disk_warned.remove(&path);
                self.request_marks(&path);
                WebSaveResult::Saved { epoch: actual }
            }
            Err(SaveError::Conflict(message)) => {
                self.conflict_result(document, index, actual, path, message)
            }
            Err(SaveError::Io(err)) => WebSaveResult::IoFailure {
                epoch: actual,
                message: err.to_string(),
            },
        }
    }

    fn conflict_result(
        &mut self,
        document: DocumentRef,
        index: usize,
        epoch: EditEpoch,
        path: PathBuf,
        message: String,
    ) -> WebSaveResult {
        let observed = match buffer::observe_target(&path) {
            Ok(observed) => observed,
            Err(err) => {
                return WebSaveResult::IoFailure {
                    epoch,
                    message: err.to_string(),
                };
            }
        };
        let decision = self.web_edit.issue_decision(PendingOverwrite {
            document,
            buffer_id: self.buffers[index].identity(),
            path,
            epoch,
            observed,
        });
        WebSaveResult::Conflict(WebSaveConflict {
            epoch,
            message,
            decision,
            observed_version: observed_version(observed),
        })
    }

    fn unique_web_buffer_index(&self, path: &Path) -> Result<usize, OpenWebDocumentError> {
        let matches: Vec<usize> = self
            .buffers
            .iter()
            .enumerate()
            .filter_map(|(index, buffer)| {
                buffer
                    .path
                    .as_deref()
                    .is_some_and(|open| robotou_core::same_file(open, path))
                    .then_some(index)
            })
            .collect();
        let [index] = matches.as_slice() else {
            if matches.is_empty() {
                return Err(OpenWebDocumentError::Closed);
            }
            let first = self.buffers[matches[0]].rope.to_string();
            let texts_diverge = matches[1..]
                .iter()
                .any(|index| self.buffers[*index].rope != first.as_str());
            return Err(OpenWebDocumentError::ReconciliationRequired {
                buffers: matches.len(),
                texts_diverge,
            });
        };
        Ok(*index)
    }

    fn web_buffer_index(&self, document: DocumentRef) -> Option<usize> {
        let id = self.web_edit.buffer_id(document)?;
        self.buffers
            .iter()
            .position(|buffer| buffer.identity() == id)
    }

    fn snapshot_for_index(&self, document: DocumentRef, index: usize) -> DocumentSnapshot {
        let buffer = &self.buffers[index];
        DocumentSnapshot {
            document,
            epoch: EditEpoch(buffer.edit_epoch()),
            text: buffer.rope.to_string(),
            dirty: buffer.dirty(),
        }
    }
}

pub(crate) fn core_apply_result(result: WebApplyResult) -> DocumentApplyResult {
    match result {
        WebApplyResult::Applied(snapshot) => DocumentApplyResult::Applied(snapshot),
        WebApplyResult::Stale { current } => DocumentApplyResult::Stale { current },
        WebApplyResult::Busy => DocumentApplyResult::Refused {
            message: robotou_core::t!("file publication is finishing; try editing again"),
            retryable: true,
        },
        WebApplyResult::ReadOnly => DocumentApplyResult::Refused {
            message: "This editor buffer is read-only.".into(),
            retryable: false,
        },
        WebApplyResult::NotUtf8 => DocumentApplyResult::Refused {
            message: "The browser draft is not valid UTF-8.".into(),
            retryable: false,
        },
        WebApplyResult::TooLarge { limit } => DocumentApplyResult::Refused {
            message: format!("The browser draft exceeds the {limit}-byte editor limit."),
            retryable: false,
        },
        WebApplyResult::Closed => DocumentApplyResult::Closed,
    }
}

fn observed_version(observed: ObservedTarget) -> String {
    match observed {
        ObservedTarget::Missing => "missing".into(),
        ObservedTarget::Present(version) => {
            format!("{}:{:016x}", version.size, version.hash)
        }
    }
}

pub(crate) fn core_save_result(result: WebSaveResult) -> DocumentSaveResult {
    match result {
        WebSaveResult::Saved { epoch } => DocumentSaveResult::Saved {
            epoch,
            location: SaveLocation::Local,
        },
        WebSaveResult::Stale { expected, actual } => DocumentSaveResult::Stale { expected, actual },
        WebSaveResult::Conflict(conflict) => DocumentSaveResult::Conflict {
            epoch: conflict.epoch,
            stage: SaveStage::Local,
            message: conflict.message,
            decision: conflict.decision.into(),
            observed_version: conflict.observed_version,
        },
        WebSaveResult::IoFailure { epoch, message } => DocumentSaveResult::IoFailure {
            epoch,
            stage: SaveStage::Local,
            message,
        },
        WebSaveResult::Closed | WebSaveResult::ReadOnly => DocumentSaveResult::Closed,
    }
}

pub(crate) fn overwrite_from_contract(
    pane: &mut EditorPane,
    overwrite: robotou_core::web_edit::DocumentOverwrite,
    ctx: &mut Ctx,
) -> DocumentSaveResult {
    core_save_result(pane.overwrite_web_text(
        WebOverwrite {
            document: overwrite.document,
            expected_epoch: overwrite.expected_epoch,
            operation: overwrite.operation,
            decision: overwrite.decision.into(),
        },
        ctx,
    ))
}

pub(crate) fn apply_from_contract(
    pane: &mut EditorPane,
    apply: DocumentApply,
    ctx: &mut Ctx,
) -> DocumentApplyResult {
    core_apply_result(pane.apply_web_text(
        apply.document,
        apply.expected_epoch,
        apply.operation,
        apply.text.as_bytes(),
        ctx,
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use robotou_core::{Pane, Request};
    use tempfile::TempDir;

    use super::*;
    use crate::buffer::Buffer;

    fn file(dir: &TempDir, name: &str, text: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, text).unwrap();
        path
    }

    fn apply(
        pane: &mut EditorPane,
        snapshot: &DocumentSnapshot,
        operation: u64,
        text: &[u8],
        ctx: &mut Ctx,
    ) -> WebApplyResult {
        pane.apply_web_text(
            snapshot.document,
            snapshot.epoch,
            EditOperationId(operation),
            text,
            ctx,
        )
    }

    #[test]
    fn staged_apply_preserves_dirty_text_is_one_undo_step_and_sends_lsp_without_saving() {
        let dir = TempDir::new().unwrap();
        let path = file(&dir, "page.md", "disk\n");
        let mut pane = EditorPane::new();
        pane.open(&path).unwrap();
        pane.insert_text("dirty ");
        let snapshot = pane.open_web_document(&path).unwrap();
        assert_eq!(snapshot.text, "dirty disk\n");
        let undo_before = pane.buffers[0].undo.len();
        let mut ctx = Ctx::new();
        pane.flush_lsp(&mut ctx);
        ctx.take_requests();

        let result = apply(&mut pane, &snapshot, 1, b"web draft\n", &mut ctx);
        let WebApplyResult::Applied(applied) = result else {
            panic!("expected applied result");
        };
        assert!(applied.epoch > snapshot.epoch);
        assert_eq!(pane.buffers[0].undo.len(), undo_before + 1);
        assert_eq!(
            pane.apply_web_text(
                snapshot.document,
                snapshot.epoch,
                EditOperationId(1),
                b"web draft\n",
                &mut ctx,
            ),
            WebApplyResult::Applied(applied.clone())
        );
        assert_eq!(pane.buffers[0].undo.len(), undo_before + 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), "disk\n");
        assert!(pane.buffers[0].dirty());
        assert!(ctx.take_requests().iter().any(|request| matches!(
            request,
            Request::LspSync(DocSync::Change { path: changed, .. }) if changed == &path
        )));

        pane.undo();
        assert_eq!(pane.buffers[0].rope.to_string(), "dirty disk\n");
        assert!(
            pane.buffers[0].dirty(),
            "the pre-existing dirty text is restored"
        );
    }

    #[test]
    fn transient_publication_refusal_preserves_state_and_allows_retry() {
        let dir = TempDir::new().unwrap();
        let path = file(&dir, "busy.md", "kept");
        let mut pane = EditorPane::new();
        pane.open(&path).unwrap();
        let snapshot = pane.open_web_document(&path).unwrap();
        pane.set_dirty_path_hook(Some(robotou_core::DirtyPathHook::new_checked_normalized(
            Path::to_path_buf,
            |_, dirty| !dirty,
        )));
        let undo = pane.buffers[0].undo.len();
        let mut ctx = Ctx::new();
        let refused = pane.apply_web_text(
            snapshot.document,
            snapshot.epoch,
            EditOperationId(70),
            b"browser draft",
            &mut ctx,
        );
        assert_eq!(refused, WebApplyResult::Busy);
        assert_eq!(pane.buffers[0].rope.to_string(), "kept");
        assert_eq!(pane.buffers[0].undo.len(), undo);

        pane.set_dirty_path_hook(None);
        assert!(matches!(
            pane.apply_web_text(
                snapshot.document,
                snapshot.epoch,
                EditOperationId(71),
                b"browser draft",
                &mut ctx,
            ),
            WebApplyResult::Applied(_)
        ));
        assert_eq!(pane.buffers[0].rope.to_string(), "browser draft");
    }

    #[test]
    fn staged_apply_rejects_stale_closed_and_read_only_documents() {
        let dir = TempDir::new().unwrap();
        let path = file(&dir, "page.html", "one");
        let mut pane = EditorPane::new();
        pane.open(&path).unwrap();
        let snapshot = pane.open_web_document(&path).unwrap();
        pane.insert_text("x");
        let mut ctx = Ctx::new();
        assert!(matches!(
            apply(&mut pane, &snapshot, 2, b"stale", &mut ctx),
            WebApplyResult::Stale { .. }
        ));
        assert_eq!(pane.buffers[0].rope.to_string(), "xone");

        let current = pane.web_snapshot(snapshot.document).unwrap();
        pane.buffers[0].read_only = true;
        assert_eq!(
            apply(&mut pane, &current, 3, b"no", &mut ctx),
            WebApplyResult::ReadOnly
        );
        pane.buffers.remove(0);
        assert_eq!(
            apply(&mut pane, &current, 4, b"closed", &mut ctx),
            WebApplyResult::Closed
        );
        assert!(pane.web_edit.documents.is_empty());
        assert!(pane.web_edit.applies.is_empty());
        assert!(pane.web_edit.decisions.is_empty());
    }

    #[test]
    fn apply_replay_cache_has_a_byte_budget_and_revocation_releases_document_state() {
        let dir = TempDir::new().unwrap();
        let path = file(&dir, "large.md", "seed");
        let mut pane = EditorPane::new();
        pane.open(&path).unwrap();
        let mut snapshot = pane.open_web_document(&path).unwrap();
        let mut ctx = Ctx::new();
        let large = vec![b'x'; 4 * 1024 * 1024];
        for operation in 100..112 {
            let WebApplyResult::Applied(applied) = pane.apply_web_text(
                snapshot.document,
                snapshot.epoch,
                EditOperationId(operation),
                &large,
                &mut ctx,
            ) else {
                panic!("large apply failed");
            };
            snapshot = applied;
        }
        assert!(pane.web_edit.apply_bytes <= 32 * 1024 * 1024);
        assert!(pane.web_edit.applies.len() <= 8);
        pane.revoke_web_document(snapshot.document);
        assert_eq!(pane.web_snapshot(snapshot.document), None);
        assert_eq!(pane.web_edit.apply_bytes, 0);
        assert!(pane.web_edit.applies.is_empty());
        assert!(pane.buffers[0].dirty());
    }

    #[test]
    fn staged_apply_rejects_non_utf8_and_oversized_bodies() {
        let dir = TempDir::new().unwrap();
        let path = file(&dir, "page.md", "kept");
        let mut pane = EditorPane::new();
        pane.open(&path).unwrap();
        let snapshot = pane.open_web_document(&path).unwrap();
        let mut ctx = Ctx::new();
        assert_eq!(
            apply(&mut pane, &snapshot, 5, &[0xff], &mut ctx),
            WebApplyResult::NotUtf8
        );
        let too_large = vec![b'x'; MAX_FILE_BYTES as usize + 1];
        assert_eq!(
            apply(&mut pane, &snapshot, 6, &too_large, &mut ctx),
            WebApplyResult::TooLarge {
                limit: MAX_FILE_BYTES
            }
        );
        assert_eq!(pane.buffers[0].rope.to_string(), "kept");
        assert_eq!(fs::read_to_string(path).unwrap(), "kept");
    }

    #[test]
    fn duplicate_same_path_buffers_require_explicit_reconciliation() {
        let dir = TempDir::new().unwrap();
        let path = file(&dir, "page.md", "disk");
        let mut pane = EditorPane::new();
        pane.buffers
            .push(Buffer::from_text(Some(path.clone()), "first"));
        pane.buffers
            .push(Buffer::from_text(Some(path.clone()), "second"));
        assert_eq!(
            pane.open_web_document(&path),
            Err(OpenWebDocumentError::ReconciliationRequired {
                buffers: 2,
                texts_diverge: true,
            })
        );
        pane.buffers[1].replace_text("first").unwrap();
        assert_eq!(
            pane.open_web_document(&path),
            Err(OpenWebDocumentError::ReconciliationRequired {
                buffers: 2,
                texts_diverge: false,
            })
        );
    }

    #[test]
    fn save_by_document_ignores_focus_flushes_lsp_and_emits_one_file_saved() {
        let dir = TempDir::new().unwrap();
        let background = file(&dir, "background.md", "old");
        let focused = file(&dir, "focused.md", "focus");
        let mut pane = EditorPane::new();
        pane.open(&background).unwrap();
        let snapshot = pane.open_web_document(&background).unwrap();
        pane.open(&focused).unwrap();
        pane.insert_text("dirty ");
        let mut ctx = Ctx::new();
        let WebApplyResult::Applied(applied) =
            apply(&mut pane, &snapshot, 7, b"saved background", &mut ctx)
        else {
            panic!("apply failed");
        };
        ctx.take_requests();
        let save = DocumentSave {
            document: applied.document,
            expected_epoch: applied.epoch,
            operation: EditOperationId(8),
        };
        assert_eq!(
            pane.save_web_text(save, &mut ctx),
            WebSaveResult::Saved {
                epoch: applied.epoch
            }
        );
        assert_eq!(fs::read_to_string(&background).unwrap(), "saved background");
        assert_eq!(fs::read_to_string(&focused).unwrap(), "focus");
        assert!(pane.buffers[pane.active].dirty());
        let requests = ctx.take_requests();
        assert_eq!(
            requests
                .iter()
                .filter(
                    |request| matches!(request, Request::FileSaved(path) if path == &background)
                )
                .count(),
            1
        );
        assert!(requests.iter().any(|request| matches!(
            request,
            Request::LspSync(DocSync::Save { path }) if path == &background
        )));

        assert_eq!(
            pane.save_web_text(save, &mut ctx),
            WebSaveResult::Saved {
                epoch: applied.epoch
            }
        );
        assert!(
            ctx.take_requests().is_empty(),
            "a duplicate operation is acknowledged only"
        );
    }

    #[test]
    fn changed_target_conflict_keeps_dirty_text_and_overwrite_is_version_bound() {
        let dir = TempDir::new().unwrap();
        let path = file(&dir, "page.html", "base");
        let mut pane = EditorPane::new();
        pane.open(&path).unwrap();
        let snapshot = pane.open_web_document(&path).unwrap();
        let mut ctx = Ctx::new();
        let WebApplyResult::Applied(applied) = apply(&mut pane, &snapshot, 9, b"mine", &mut ctx)
        else {
            panic!("apply failed");
        };
        fs::write(&path, "theirs one").unwrap();
        let WebSaveResult::Conflict(first) = pane.save_web_text(
            DocumentSave {
                document: applied.document,
                expected_epoch: applied.epoch,
                operation: EditOperationId(10),
            },
            &mut ctx,
        ) else {
            panic!("expected conflict");
        };
        assert_eq!(fs::read_to_string(&path).unwrap(), "theirs one");
        assert!(pane.buffers[0].dirty());
        assert!(matches!(
            core_save_result(WebSaveResult::Conflict(first.clone())),
            DocumentSaveResult::Conflict {
                decision,
                ref observed_version,
                ..
            } if decision == first.decision.into() && !observed_version.is_empty()
        ));

        fs::write(&path, "theirs two").unwrap();
        let WebSaveResult::Conflict(second) = pane.overwrite_web_text(
            WebOverwrite {
                document: applied.document,
                expected_epoch: applied.epoch,
                operation: EditOperationId(11),
                decision: first.decision,
            },
            &mut ctx,
        ) else {
            panic!("a changed target must re-prompt");
        };
        assert_eq!(fs::read_to_string(&path).unwrap(), "theirs two");
        assert!(pane.buffers[0].dirty());

        assert_eq!(
            pane.overwrite_web_text(
                WebOverwrite {
                    document: applied.document,
                    expected_epoch: applied.epoch,
                    operation: EditOperationId(12),
                    decision: second.decision,
                },
                &mut ctx,
            ),
            WebSaveResult::Saved {
                epoch: applied.epoch
            }
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine");
    }

    #[test]
    fn deleted_and_new_disk_targets_use_existing_conflict_checks_without_loss() {
        let dir = TempDir::new().unwrap();
        let deleted = file(&dir, "deleted.md", "base");
        let mut pane = EditorPane::new();
        pane.open(&deleted).unwrap();
        let snapshot = pane.open_web_document(&deleted).unwrap();
        let mut ctx = Ctx::new();
        let WebApplyResult::Applied(applied) =
            apply(&mut pane, &snapshot, 13, b"mine deleted", &mut ctx)
        else {
            panic!("apply failed");
        };
        fs::remove_file(&deleted).unwrap();
        assert!(matches!(
            pane.save_web_text(
                DocumentSave {
                    document: applied.document,
                    expected_epoch: applied.epoch,
                    operation: EditOperationId(14),
                },
                &mut ctx,
            ),
            WebSaveResult::Conflict(_)
        ));
        assert!(!deleted.exists());
        assert_eq!(pane.buffers[0].rope.to_string(), "mine deleted");
        assert!(pane.buffers[0].dirty());

        let new_path = dir.path().join("new.md");
        pane.buffers
            .push(Buffer::from_text(Some(new_path.clone()), ""));
        let new_snapshot = pane.open_web_document(&new_path).unwrap();
        let WebApplyResult::Applied(new_applied) =
            apply(&mut pane, &new_snapshot, 15, b"mine new", &mut ctx)
        else {
            panic!("apply failed");
        };
        fs::write(&new_path, "made elsewhere").unwrap();
        assert!(matches!(
            pane.save_web_text(
                DocumentSave {
                    document: new_applied.document,
                    expected_epoch: new_applied.epoch,
                    operation: EditOperationId(16),
                },
                &mut ctx,
            ),
            WebSaveResult::Conflict(_)
        ));
        assert_eq!(fs::read_to_string(&new_path).unwrap(), "made elsewhere");
        assert_eq!(pane.buffers[1].rope.to_string(), "mine new");
        assert!(pane.buffers[1].dirty());
    }

    #[test]
    fn io_failed_save_keeps_the_buffer_dirty_and_text_intact() {
        let dir = TempDir::new().unwrap();
        let folder = dir.path().join("gone");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("page.md");
        fs::write(&path, "base").unwrap();
        let mut pane = EditorPane::new();
        pane.open(&path).unwrap();
        let snapshot = pane.open_web_document(&path).unwrap();
        let mut ctx = Ctx::new();
        let WebApplyResult::Applied(applied) =
            apply(&mut pane, &snapshot, 18, b"kept draft", &mut ctx)
        else {
            panic!("apply failed");
        };
        // A folder now stands where the file was: writing it fails with an I/O error on every
        // platform (a vanished parent reads as "deleted elsewhere" on Windows instead).
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(matches!(
            pane.save_web_text(
                DocumentSave {
                    document: applied.document,
                    expected_epoch: applied.epoch,
                    operation: EditOperationId(19),
                },
                &mut ctx,
            ),
            WebSaveResult::IoFailure { .. }
        ));
        assert_eq!(pane.buffers[0].rope.to_string(), "kept draft");
        assert!(pane.buffers[0].dirty());
    }

    #[test]
    fn trait_seam_reports_stale_and_closed_by_stable_document_identity() {
        let dir = TempDir::new().unwrap();
        let path = file(&dir, "page.md", "one");
        let mut pane = EditorPane::new();
        pane.open(&path).unwrap();
        let snapshot = pane.open_web_document(&path).unwrap();
        pane.insert_text("x");
        let result = Pane::apply_web_document(
            &mut pane,
            DocumentApply {
                document: snapshot.document,
                expected_epoch: snapshot.epoch,
                operation: EditOperationId(17),
                text: "draft".into(),
            },
            &mut Ctx::new(),
        );
        assert!(matches!(result, Some(DocumentApplyResult::Stale { .. })));
        pane.buffers.clear();
        assert_eq!(Pane::web_document_snapshot(&pane, snapshot.document), None);
    }
}

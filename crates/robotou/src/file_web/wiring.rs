//! App-thread coordination for FileWeb sessions.
//!
//! The HTTP worker owns no editor state. It sends typed requests through [`AppEndpoint`], and this
//! coordinator validates the pinned workspace/document before touching an editor bridge.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

#[path = "asset_wiring.rs"]
pub(crate) mod asset_wiring;
use robotou_core::web_edit::{
    DocumentApply, DocumentApplyResult, DocumentOverwrite, DocumentRef, DocumentSave,
    DocumentSaveResult, DocumentSnapshot, EditEpoch, EditOperationId, OverwriteDecisionId,
    SaveLocation, SaveStage,
};
use robotou_core::{Ctx, Pane, PaneId};

use super::api::ApiConfig;
use super::app::{
    AppCommand, AppEndpoint, AppReply, ApplyResult, DocumentKind, DocumentModel, OperationId,
    ResourceReport, SaveConflict, SaveResult,
};
use super::session::{ContentGrant, DocumentIdentity, SessionBootstrap, WorkspaceGeneration};
use super::FileWebService;
use crate::web_local::ConnectionLimits;

const MAX_REQUESTS_PER_POLL: usize = 64;
const MAX_PREVIEW_WORKERS: usize = 4;
const PREVIEW_SOURCE_LIMIT: usize = 256 * 1024 * 1024;
const PREVIEW_STAGING_LIMIT: usize = MAX_PREVIEW_WORKERS * PREVIEW_SOURCE_LIMIT;
static ACTIVE_PREVIEW_WORKERS: AtomicUsize = AtomicUsize::new(0);
static RESERVED_PREVIEW_STAGING_BYTES: AtomicUsize = AtomicUsize::new(0);

struct PreviewWorkPermit;

impl PreviewWorkPermit {
    fn acquire() -> Result<Self, String> {
        let active = ACTIVE_PREVIEW_WORKERS.fetch_add(1, Ordering::AcqRel);
        if active >= MAX_PREVIEW_WORKERS {
            ACTIVE_PREVIEW_WORKERS.fetch_sub(1, Ordering::AcqRel);
            return Err("too many preview acquisition jobs are running".into());
        }
        let reserved =
            RESERVED_PREVIEW_STAGING_BYTES.fetch_add(PREVIEW_SOURCE_LIMIT, Ordering::AcqRel);
        if reserved.saturating_add(PREVIEW_SOURCE_LIMIT) > PREVIEW_STAGING_LIMIT {
            RESERVED_PREVIEW_STAGING_BYTES.fetch_sub(PREVIEW_SOURCE_LIMIT, Ordering::AcqRel);
            ACTIVE_PREVIEW_WORKERS.fetch_sub(1, Ordering::AcqRel);
            return Err("the preview acquisition byte budget is busy".into());
        }
        Ok(Self)
    }
}

impl Drop for PreviewWorkPermit {
    fn drop(&mut self) {
        RESERVED_PREVIEW_STAGING_BYTES.fetch_sub(PREVIEW_SOURCE_LIMIT, Ordering::AcqRel);
        ACTIVE_PREVIEW_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone)]
pub struct RegisteredDocument {
    pub identity: DocumentIdentity,
    pub kind: DocumentKind,
    pub title: String,
    pub display_path: String,
    pub workspace_label: String,
    pub location_label: String,
    pub preview_url: Option<String>,
    pub preview_generation: u64,
    pub resources: ResourceReport,
    pub remote: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseRisk {
    Safe,
    PendingWebEdit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleState {
    pub sessions: usize,
    pub pending_web_edits: usize,
}

impl LifecycleState {
    pub fn risk(self) -> CloseRisk {
        if self.pending_web_edits > 0 {
            CloseRisk::PendingWebEdit
        } else {
            CloseRisk::Safe
        }
    }
}

pub struct RemoteAssetPrepared {
    source_reader: std::sync::Arc<dyn super::assets::FrozenAssetSource>,
    root_path: robotou_core::scoped_fs::ScopedPath,
    platform: robotou_core::scoped_fs::EndpointPlatform,
    approved_parent: robotou_core::scoped_fs::ScopedPath,
    name: String,
}

pub struct RemotePreviewPrepared {
    source_reader: std::sync::Arc<dyn super::assets::FrozenAssetSource>,
    root_path: robotou_core::scoped_fs::ScopedPath,
    platform: robotou_core::scoped_fs::EndpointPlatform,
    approved_parent: robotou_core::scoped_fs::ScopedPath,
    name: String,
}

pub trait DocumentBridge {
    fn snapshot(&mut self, document: DocumentRef) -> Option<DocumentSnapshot>;
    fn is_open(&self, document: DocumentRef) -> bool;
    fn apply(&mut self, apply: DocumentApply, ctx: &mut Ctx) -> Option<DocumentApplyResult>;
    fn save(&mut self, save: DocumentSave, ctx: &mut Ctx) -> Option<DocumentSaveResult>;
    fn overwrite(
        &mut self,
        _overwrite: DocumentOverwrite,
        _ctx: &mut Ctx,
    ) -> Option<DocumentSaveResult> {
        None
    }
    fn revoke(&mut self, _document: DocumentRef) {}
    fn dirty_paths(&self) -> HashSet<PathBuf> {
        HashSet::new()
    }
    fn publication_gate(&self) -> Option<std::sync::Arc<robotou_core::LocalPublicationGate>> {
        None
    }
    fn prepare_remote_assets(
        &mut self,
        _path: &Path,
        _session_generation: u64,
        _cancelled: std::sync::Arc<AtomicBool>,
    ) -> Option<Result<RemoteAssetPrepared, String>> {
        None
    }
    fn prepare_remote_preview(
        &mut self,
        _path: &Path,
        _session_generation: u64,
        _cancelled: std::sync::Arc<AtomicBool>,
    ) -> Option<Result<RemotePreviewPrepared, String>> {
        None
    }
}

pub struct PaneBridge<'a> {
    pub panes: &'a mut HashMap<PaneId, Box<dyn Pane>>,
    pub remote: &'a mut crate::remote::RemoteState,
    pub workspace_generation: u64,
    pub publication_gate: std::sync::Arc<robotou_core::LocalPublicationGate>,
}

impl DocumentBridge for PaneBridge<'_> {
    fn snapshot(&mut self, document: DocumentRef) -> Option<DocumentSnapshot> {
        self.panes
            .values()
            .find_map(|pane| pane.web_document_snapshot(document))
    }

    fn is_open(&self, document: DocumentRef) -> bool {
        self.panes
            .values()
            .any(|pane| pane.has_web_document(document))
    }

    fn apply(&mut self, apply: DocumentApply, ctx: &mut Ctx) -> Option<DocumentApplyResult> {
        let owner = self
            .panes
            .iter()
            .find_map(|(id, pane)| pane.web_document_snapshot(apply.document).map(|_| *id))?;
        self.panes.get_mut(&owner)?.apply_web_document(apply, ctx)
    }

    fn save(&mut self, save: DocumentSave, ctx: &mut Ctx) -> Option<DocumentSaveResult> {
        let owner = self
            .panes
            .iter()
            .find_map(|(id, pane)| pane.web_document_snapshot(save.document).map(|_| *id))?;
        self.panes.get_mut(&owner)?.save_web_document(save, ctx)
    }

    fn overwrite(
        &mut self,
        overwrite: DocumentOverwrite,
        ctx: &mut Ctx,
    ) -> Option<DocumentSaveResult> {
        let owner = self
            .panes
            .iter()
            .find_map(|(id, pane)| pane.web_document_snapshot(overwrite.document).map(|_| *id))?;
        self.panes
            .get_mut(&owner)?
            .overwrite_web_document(overwrite, ctx)
    }

    fn revoke(&mut self, document: DocumentRef) {
        for pane in self.panes.values_mut() {
            pane.revoke_web_document(document);
        }
    }

    fn dirty_paths(&self) -> HashSet<PathBuf> {
        self.panes
            .values()
            .flat_map(|pane| {
                pane.unsaved_paths()
                    .into_iter()
                    .chain(pane.active_file_operations())
            })
            .collect()
    }

    fn publication_gate(&self) -> Option<std::sync::Arc<robotou_core::LocalPublicationGate>> {
        Some(std::sync::Arc::clone(&self.publication_gate))
    }

    fn prepare_remote_assets(
        &mut self,
        path: &Path,
        session_generation: u64,
        cancelled: std::sync::Arc<AtomicBool>,
    ) -> Option<Result<RemoteAssetPrepared, String>> {
        let workspace = self.remote.workspace.as_mut()?;
        Some((|| {
            let rel = workspace
                .copies
                .rel(path)
                .ok_or_else(|| "the preview source is outside the host workspace".to_string())?;
            let platform = if workspace.windows {
                robotou_core::scoped_fs::EndpointPlatform::Windows
            } else {
                robotou_core::scoped_fs::EndpointPlatform::Unix
            };
            let root_path =
                robotou_core::scoped_fs::ScopedPath::parse(Path::new(rel.as_str()), platform)
                    .map_err(|error| format!("invalid host preview path: {error}"))?;
            let permit = workspace.file_ops.issue_file_web_preview(
                self.workspace_generation,
                session_generation,
                &rel,
            )?;
            let parent = rel
                .as_str()
                .rsplit_once('/')
                .map_or("", |(parent, _)| parent);
            let approved_parent =
                robotou_core::scoped_fs::ScopedPath::parse(Path::new(parent), platform)
                    .map_err(|error| format!("invalid host preview parent: {error}"))?;
            Ok(RemoteAssetPrepared {
                source_reader: std::sync::Arc::new(RemotePreviewSource { permit, cancelled }),
                root_path,
                platform,
                approved_parent,
                name: rel
                    .as_str()
                    .rsplit_once('/')
                    .map_or(rel.as_str(), |(_, name)| name)
                    .to_string(),
            })
        })())
    }

    fn prepare_remote_preview(
        &mut self,
        path: &Path,
        session_generation: u64,
        cancelled: std::sync::Arc<AtomicBool>,
    ) -> Option<Result<RemotePreviewPrepared, String>> {
        let assets = self.prepare_remote_assets(path, session_generation, cancelled)?;
        Some(assets.map(|assets| RemotePreviewPrepared {
            source_reader: assets.source_reader,
            root_path: assets.root_path,
            platform: assets.platform,
            approved_parent: assets.approved_parent,
            name: assets.name,
        }))
    }
}

pub fn open_editor_document(
    panes: &mut HashMap<PaneId, Box<dyn Pane>>,
    document: DocumentRef,
    path: &Path,
) -> Result<DocumentSnapshot, String> {
    let mut opened = None;
    let mut duplicate_owner = false;
    for pane in panes.values_mut() {
        match pane.bind_web_document(document, path) {
            Some(Ok(snapshot)) if opened.is_none() => opened = Some(snapshot),
            Some(Ok(_)) => duplicate_owner = true,
            Some(Err(_)) | None => {}
        }
    }
    if duplicate_owner {
        for pane in panes.values_mut() {
            pane.revoke_web_document(document);
        }
        return Err(
            "The file is open in more than one editor; reconcile those buffers first.".into(),
        );
    }
    opened.ok_or_else(|| "Open the file in an editor before using web editing.".into())
}

pub(crate) struct LocalPreview {
    pub(crate) workspace_root: PathBuf,
    pub(crate) path: PathBuf,
    pub(crate) source_kind: super::assets::AssetKind,
    pub(crate) profile: super::content::OriginProfile,
    pub(crate) control_origin: String,
    pub(crate) rendered_epoch: u64,
    pub(crate) cancelled: std::sync::Arc<AtomicBool>,
    pub(crate) lease: asset_wiring::PreviewLease,
}

struct OpenCompletion {
    lifecycle_generation: u64,
    cancelled: std::sync::Arc<AtomicBool>,
    registered: RegisteredDocument,
    workspace_root: PathBuf,
    path: PathBuf,
    source_kind: super::assets::AssetKind,
    profile: super::content::OriginProfile,
    control_origin: String,
    rendered_epoch: u64,
    result: Result<asset_wiring::PreparedPreview, String>,
}

struct LaunchCompletion {
    document: DocumentRef,
    session: super::session::SessionId,
    mode: crate::web_local::LaunchMode,
}

struct PreviewCompletion {
    document: DocumentRef,
    generation: u64,
    rendered_epoch: u64,
    result: Result<asset_wiring::PreparedPreview, String>,
}

#[derive(Clone, Copy)]
struct PreviewJob {
    generation: u64,
    requested_epoch: u64,
}

pub struct FileWebCoordinator {
    service: Option<FileWebService>,
    endpoint: Option<AppEndpoint>,
    workspace: WorkspaceGeneration,
    documents: HashMap<DocumentRef, RegisteredDocument>,
    sessions: HashMap<super::session::SessionId, DocumentRef>,
    pending_web_edits: HashMap<DocumentRef, EditEpoch>,
    local_saved_epochs: HashMap<DocumentRef, EditEpoch>,
    host_confirmed_epochs: HashMap<DocumentRef, EditEpoch>,
    remote_save_states: HashMap<DocumentRef, String>,
    remote_upload_epochs: HashMap<DocumentRef, HashMap<u64, EditEpoch>>,
    local_previews: HashMap<DocumentRef, LocalPreview>,
    preview_jobs: HashMap<DocumentRef, PreviewJob>,
    preview_job_high_water: HashMap<DocumentRef, u64>,
    preview_sender: Sender<PreviewCompletion>,
    preview_results: Receiver<PreviewCompletion>,
    open_sender: Sender<OpenCompletion>,
    open_results: Receiver<OpenCompletion>,
    launch_sender: Sender<LaunchCompletion>,
    launch_results: Receiver<LaunchCompletion>,
    pending_opens: HashMap<DocumentRef, std::sync::Arc<AtomicBool>>,
    lifecycle_generation: u64,
    next_document: u64,
    next_operation: u64,
}

impl Default for FileWebCoordinator {
    fn default() -> Self {
        let (preview_sender, preview_results) = mpsc::channel();
        let (open_sender, open_results) = mpsc::channel();
        let (launch_sender, launch_results) = mpsc::channel();
        Self {
            service: None,
            endpoint: None,
            workspace: WorkspaceGeneration(0),
            documents: HashMap::new(),
            sessions: HashMap::new(),
            pending_web_edits: HashMap::new(),
            local_saved_epochs: HashMap::new(),
            host_confirmed_epochs: HashMap::new(),
            remote_save_states: HashMap::new(),
            remote_upload_epochs: HashMap::new(),
            local_previews: HashMap::new(),
            preview_jobs: HashMap::new(),
            preview_job_high_water: HashMap::new(),
            preview_sender,
            preview_results,
            open_sender,
            open_results,
            launch_sender,
            launch_results,
            pending_opens: HashMap::new(),
            lifecycle_generation: 1,
            next_document: 0,
            next_operation: 0,
        }
    }
}

impl Drop for FileWebCoordinator {
    fn drop(&mut self) {
        if let Some(service) = &self.service {
            service.api().shutdown();
        }
        for preview in self.local_previews.drain().map(|(_, preview)| preview) {
            preview.cancelled.store(true, Ordering::Release);
            preview.lease.release();
        }
    }
}

impl FileWebCoordinator {
    pub fn new(endpoint: AppEndpoint, workspace: WorkspaceGeneration) -> Self {
        let mut coordinator = Self::default();
        coordinator.endpoint = Some(endpoint);
        coordinator.workspace = workspace;
        coordinator
    }

    pub fn set_endpoint(&mut self, endpoint: AppEndpoint) {
        self.endpoint = Some(endpoint);
    }

    pub fn ensure_service(&mut self) -> Result<(), String> {
        if self.service.is_some() {
            return Ok(());
        }
        let (service, endpoint) =
            FileWebService::start(ConnectionLimits::default(), ApiConfig::default())
                .map_err(|error| format!("cannot start the local preview service: {error}"))?;
        self.endpoint = Some(endpoint);
        self.service = Some(service);
        Ok(())
    }

    pub fn open_session(
        &mut self,
        document: RegisteredDocument,
        content: ContentGrant,
    ) -> Result<(SessionBootstrap, String), String> {
        self.ensure_service()?;
        let service = self.service.as_ref().expect("service was started");
        let bootstrap = service
            .open_document(document.identity, content)
            .map_err(|error| format!("cannot open web preview: {error:?}"))?;
        let launch_url = service.launch_url(&bootstrap);
        self.sessions
            .insert(bootstrap.session, document.identity.document);
        self.register_document(document);
        Ok((bootstrap, launch_url))
    }

    pub fn rollback_session(&mut self, session: super::session::SessionId) {
        if let Some(document) = self.sessions.remove(&session) {
            self.unregister_document(document);
        }
        if let Some(service) = &self.service {
            service
                .api()
                .revoke_session(session, super::session::RevokeReason::LaunchFailed);
        }
    }

    #[cfg(test)]
    pub(crate) fn revoke_session_for_test(&self, session: super::session::SessionId) {
        if let Some(service) = &self.service {
            service
                .api()
                .revoke_session(session, super::session::RevokeReason::AuthenticatedClose);
        }
    }

    pub fn issue_document(&mut self) -> DocumentRef {
        self.next_document = self.next_document.wrapping_add(1).max(1);
        DocumentRef {
            id: robotou_core::web_edit::DocumentId(self.next_document),
            generation: robotou_core::web_edit::DocumentGeneration(self.workspace.0),
        }
    }

    pub fn register_document(&mut self, document: RegisteredDocument) {
        self.documents.insert(document.identity.document, document);
    }

    pub(crate) fn document_for_preview_path(&self, path: &Path) -> Option<DocumentRef> {
        self.local_previews.iter().find_map(|(document, preview)| {
            robotou_core::same_file(&preview.path, path).then_some(*document)
        })
    }

    pub(crate) fn saved_epoch_for_preview_path(&self, path: &Path) -> Option<EditEpoch> {
        let document = self.document_for_preview_path(path)?;
        self.local_saved_epochs.get(&document).copied()
    }

    pub fn unregister_document(&mut self, document: DocumentRef) {
        if let Some(cancelled) = self.pending_opens.remove(&document) {
            cancelled.store(true, Ordering::Release);
        }
        self.documents.remove(&document);
        if let Some(preview) = self.local_previews.remove(&document) {
            preview.cancelled.store(true, Ordering::Release);
            preview.lease.release();
        }
        self.preview_jobs.remove(&document);
        self.preview_job_high_water.remove(&document);
        self.pending_web_edits.remove(&document);
        self.local_saved_epochs.remove(&document);
        self.host_confirmed_epochs.remove(&document);
        self.remote_save_states.remove(&document);
        self.remote_upload_epochs.remove(&document);
        self.sessions.retain(|_, open| *open != document);
    }

    pub fn lifecycle(&self) -> LifecycleState {
        LifecycleState {
            sessions: self.sessions.len(),
            pending_web_edits: self.pending_web_edits.len(),
        }
    }

    pub fn workspace(&self) -> WorkspaceGeneration {
        self.workspace
    }

    pub(crate) fn document_refs(&self) -> Vec<DocumentRef> {
        self.documents.keys().copied().collect()
    }

    pub(crate) fn retire_workspace(&mut self) {
        if let Some(service) = &self.service {
            service.api().revoke_workspace(self.workspace);
        }
    }

    pub fn switch_workspace(&mut self, workspace: WorkspaceGeneration) {
        self.retire_workspace();
        self.cancel_pending_opens();
        self.lifecycle_generation = self.lifecycle_generation.wrapping_add(1).max(1);
        self.workspace = workspace;
        self.documents.clear();
        for preview in self.local_previews.drain().map(|(_, preview)| preview) {
            preview.cancelled.store(true, Ordering::Release);
            preview.lease.release();
        }
        self.sessions.clear();
        self.preview_jobs.clear();
        self.preview_job_high_water.clear();
        self.pending_web_edits.clear();
        self.local_saved_epochs.clear();
        self.host_confirmed_epochs.clear();
        self.remote_save_states.clear();
        self.remote_upload_epochs.clear();
    }

    pub fn close_all_sessions(&mut self) {
        self.cancel_pending_opens();
        self.lifecycle_generation = self.lifecycle_generation.wrapping_add(1).max(1);
        if let Some(service) = &self.service {
            service.api().shutdown();
        }
        self.sessions.clear();
        self.documents.clear();
        for preview in self.local_previews.drain().map(|(_, preview)| preview) {
            preview.cancelled.store(true, Ordering::Release);
            preview.lease.release();
        }
        self.preview_jobs.clear();
        self.preview_job_high_water.clear();
        self.pending_web_edits.clear();
        self.local_saved_epochs.clear();
        self.host_confirmed_epochs.clear();
        self.remote_save_states.clear();
        self.remote_upload_epochs.clear();
    }

    fn cancel_pending_opens(&mut self) {
        for cancelled in self.pending_opens.drain().map(|(_, cancelled)| cancelled) {
            cancelled.store(true, Ordering::Release);
        }
    }

    pub(crate) fn update_remote_save_state(
        &mut self,
        path: &Path,
        state: &str,
        confirmed: bool,
        upload_generation: Option<u64>,
        saved_epoch: Option<EditEpoch>,
    ) {
        let documents = self
            .local_previews
            .iter()
            .filter_map(|(document, preview)| {
                robotou_core::same_file(&preview.path, path).then_some(*document)
            })
            .collect::<Vec<_>>();
        for document in documents {
            self.remote_save_states.insert(document, state.into());
            if let Some(epoch) = saved_epoch {
                self.local_saved_epochs.insert(document, epoch);
                if confirmed {
                    self.host_confirmed_epochs.insert(document, epoch);
                    self.remote_upload_epochs.remove(&document);
                }
            }
            if let Some(generation) = upload_generation {
                if confirmed {
                    if let Some(epoch) = self
                        .remote_upload_epochs
                        .get_mut(&document)
                        .and_then(|epochs| epochs.remove(&generation))
                    {
                        self.host_confirmed_epochs.insert(document, epoch);
                    }
                } else if let Some(epoch) = saved_epoch {
                    self.remote_upload_epochs
                        .entry(document)
                        .or_default()
                        .insert(generation, epoch);
                }
            }
        }
    }

    pub fn poll<B: DocumentBridge>(&mut self, bridge: &mut B, ctx: &mut Ctx) -> bool {
        let mut handled = false;
        while let Ok(completion) = self.open_results.try_recv() {
            handled = true;
            let document = completion.registered.identity.document;
            let admitted = completion.lifecycle_generation == self.lifecycle_generation
                && completion.registered.identity.workspace == self.workspace
                && self
                    .documents
                    .get(&document)
                    .map(|registered| registered.identity)
                    == Some(completion.registered.identity)
                && self
                    .pending_opens
                    .get(&document)
                    .is_some_and(|cancelled| !cancelled.load(Ordering::Acquire));
            self.pending_opens.remove(&document);
            if !admitted {
                if matches!(
                    completion.registered.kind,
                    DocumentKind::Markdown | DocumentKind::Html
                ) {
                    bridge.revoke(document);
                }
                self.documents.remove(&document);
                if let Ok(prepared) = completion.result {
                    prepared.lease.release();
                }
                continue;
            }
            match completion.result {
                Ok(prepared) => {
                    let grant = prepared.grant;
                    let lease = prepared.lease;
                    let viewer_url = prepared.viewer_url;
                    let mut registered = completion.registered;
                    registered.preview_url = Some(viewer_url);
                    registered.resources = ResourceReport {
                        allowed: prepared.allowed,
                        blocked: prepared.blocked_count,
                        details: prepared.blocked.clone(),
                    };
                    match self.open_session(registered.clone(), grant) {
                        Ok((bootstrap, launch_url)) => {
                            self.register_local_preview(
                                registered.identity.document,
                                LocalPreview {
                                    workspace_root: completion.workspace_root,
                                    path: completion.path,
                                    source_kind: completion.source_kind,
                                    profile: completion.profile,
                                    control_origin: completion.control_origin,
                                    rendered_epoch: completion.rendered_epoch,
                                    cancelled: completion.cancelled,
                                    lease,
                                },
                            );
                            let sender = self.launch_sender.clone();
                            let launch_document = registered.identity.document;
                            std::thread::spawn(move || {
                                let mode = crate::web_local::launch_app_window(&launch_url);
                                let _ = sender.send(LaunchCompletion {
                                    document: launch_document,
                                    session: bootstrap.session,
                                    mode,
                                });
                            });
                        }
                        Err(error) => {
                            lease.release();
                            if matches!(
                                registered.kind,
                                DocumentKind::Markdown | DocumentKind::Html
                            ) {
                                bridge.revoke(registered.identity.document);
                            }
                            ctx.notify(error);
                        }
                    }
                    if !prepared.blocked.is_empty() {
                        ctx.notify(format!(
                            "Some local preview resources were blocked: {}",
                            prepared.blocked.join("; ")
                        ));
                    }
                }
                Err(error) => {
                    self.unregister_document(completion.registered.identity.document);
                    if matches!(
                        completion.registered.kind,
                        DocumentKind::Markdown | DocumentKind::Html
                    ) {
                        bridge.revoke(completion.registered.identity.document);
                    }
                    ctx.notify(format!("Cannot prepare web preview: {error}"));
                }
            }
        }
        while let Ok(completion) = self.launch_results.try_recv() {
            handled = true;
            match completion.mode {
                crate::web_local::LaunchMode::Unavailable(message) => {
                    self.rollback_session(completion.session);
                    bridge.revoke(completion.document);
                    ctx.notify(message);
                }
                crate::web_local::LaunchMode::AppWindow(message)
                | crate::web_local::LaunchMode::SystemBrowser(message) => ctx.notify(message),
            }
        }
        while let Ok(completion) = self.preview_results.try_recv() {
            handled = true;
            if self
                .preview_jobs
                .get(&completion.document)
                .map(|job| job.generation)
                != Some(completion.generation)
            {
                if let Ok(prepared) = completion.result {
                    prepared.lease.release();
                }
                continue;
            }
            self.preview_jobs.remove(&completion.document);
            match completion.result {
                Ok(prepared) => {
                    let Some(previous) = self.local_previews.remove(&completion.document) else {
                        prepared.lease.release();
                        continue;
                    };
                    prepared.lease.promote_replacement();
                    if let (Some(service), Some(document)) = (
                        self.service.as_ref(),
                        self.documents.get(&completion.document),
                    ) {
                        service
                            .api()
                            .replace_document_content(document.identity, prepared.grant.clone());
                    }
                    let preview = LocalPreview {
                        workspace_root: previous.workspace_root,
                        path: previous.path,
                        source_kind: previous.source_kind,
                        profile: previous.profile,
                        control_origin: previous.control_origin,
                        rendered_epoch: completion.rendered_epoch,
                        cancelled: previous.cancelled,
                        lease: prepared.lease,
                    };
                    previous.lease.release();
                    self.local_previews.insert(completion.document, preview);
                    if let Some(document) = self.documents.get_mut(&completion.document) {
                        document.preview_url = Some(prepared.viewer_url);
                        document.preview_generation = document.preview_generation.saturating_add(1);
                        document.resources = ResourceReport {
                            allowed: prepared.allowed,
                            blocked: prepared.blocked_count,
                            details: prepared.blocked.clone(),
                        };
                    }
                    if !prepared.blocked.is_empty() {
                        ctx.notify(format!(
                            "Some local preview resources were blocked: {}",
                            prepared.blocked.join("; ")
                        ));
                    }
                }
                Err(error) => ctx.notify(format!(
                    "Preview refresh failed; the previous preview remains available: {error}"
                )),
            }
        }
        if let Some(service) = &self.service {
            let expired_count = service.api().expire_sessions();
            let removed = self
                .sessions
                .iter()
                .filter_map(|(session, document)| {
                    let identity = self.documents.get(document)?.identity;
                    (!service.api().is_current(super::session::SessionContext {
                        session: *session,
                        identity,
                    }))
                    .then_some((*session, *document))
                })
                .collect::<Vec<_>>();
            for (session, _) in &removed {
                self.sessions.remove(session);
            }
            let documents = removed
                .into_iter()
                .map(|(_, document)| document)
                .collect::<HashSet<_>>();
            for document in documents {
                if !self.sessions.values().any(|open| *open == document) {
                    bridge.revoke(document);
                    self.unregister_document(document);
                }
            }
            handled |= expired_count > 0;
        }
        let closed_text_documents = self
            .documents
            .values()
            .filter(|document| {
                matches!(document.kind, DocumentKind::Markdown | DocumentKind::Html)
                    && !bridge.is_open(document.identity.document)
            })
            .map(|document| document.identity.document)
            .collect::<Vec<_>>();
        for document in closed_text_documents {
            let sessions = self
                .sessions
                .iter()
                .filter_map(|(session, open)| (*open == document).then_some(*session))
                .collect::<Vec<_>>();
            if let Some(service) = &self.service {
                for session in sessions {
                    service
                        .api()
                        .revoke_session(session, super::session::RevokeReason::DocumentClosed);
                }
            }
            bridge.revoke(document);
            self.unregister_document(document);
            handled = true;
        }
        if let Some(gate) = bridge.publication_gate() {
            let dirty_paths = bridge.dirty_paths();
            gate.synchronize_dirty(dirty_paths.iter().map(PathBuf::as_path));
        }
        for _ in 0..MAX_REQUESTS_PER_POLL {
            let request = {
                let Some(endpoint) = self.endpoint.as_ref() else {
                    break;
                };
                match endpoint.try_recv() {
                    Ok(request) => request,
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                }
            };
            handled = true;
            let context = request.context;
            let identity = request.identity;
            if identity.workspace != self.workspace || context.identity != identity {
                let _ = request.respond(AppReply::Rejected {
                    message: "This preview belongs to an old workspace.".into(),
                });
                continue;
            }
            let Some(registered) = self.documents.get(&identity.document).cloned() else {
                let _ = request.respond(AppReply::Closed);
                continue;
            };
            if registered.identity != identity {
                let _ = request.respond(AppReply::Closed);
                continue;
            }
            if !matches!(&request.command, AppCommand::SessionClosed)
                && self
                    .service
                    .as_ref()
                    .is_some_and(|service| !service.api().is_current(context))
            {
                let _ = request.respond(AppReply::Closed);
                continue;
            }
            self.sessions.insert(context.session, identity.document);
            let operation = request
                .operation
                .as_ref()
                .map(|operation| self.operation_number(operation));
            let reply = match request.command.clone() {
                AppCommand::Snapshot | AppCommand::State => {
                    let snapshot = bridge.snapshot(identity.document);
                    if let Some(snapshot) = snapshot.as_ref() {
                        let remote =
                            remote_assets_for(&registered, bridge, &self.local_previews, ctx);
                        self.refresh_text_preview(&registered, snapshot, false, remote, ctx);
                    }
                    self.document_reply(&registered, snapshot, ctx)
                }
                AppCommand::Apply {
                    expected_epoch,
                    text,
                } => {
                    let operation = operation.unwrap_or_else(|| self.next_operation());
                    match bridge.apply(
                        DocumentApply {
                            document: identity.document,
                            expected_epoch: EditEpoch(expected_epoch),
                            operation: EditOperationId(operation),
                            text,
                        },
                        ctx,
                    ) {
                        Some(DocumentApplyResult::Applied(snapshot)) => {
                            self.pending_web_edits
                                .insert(identity.document, snapshot.epoch);
                            let remote =
                                remote_assets_for(&registered, bridge, &self.local_previews, ctx);
                            self.refresh_text_preview(&registered, &snapshot, false, remote, ctx);
                            AppReply::Applied(ApplyResult {
                                accepted: true,
                                current_epoch: snapshot.epoch.0,
                                current_text: None,
                            })
                        }
                        Some(DocumentApplyResult::Stale { current }) => {
                            AppReply::Applied(ApplyResult {
                                accepted: false,
                                current_epoch: current.epoch.0,
                                current_text: Some(current.text),
                            })
                        }
                        Some(DocumentApplyResult::Refused { message, retryable }) => {
                            AppReply::ApplyRefused { message, retryable }
                        }
                        Some(DocumentApplyResult::Closed) | None => AppReply::Closed,
                    }
                }
                AppCommand::Save { expected_epoch } => {
                    let operation = operation.unwrap_or_else(|| self.next_operation());
                    let result = bridge.save(
                        DocumentSave {
                            document: identity.document,
                            expected_epoch: EditEpoch(expected_epoch),
                            operation: EditOperationId(operation),
                        },
                        ctx,
                    );
                    if let Some(saved) = result.as_ref() {
                        match saved {
                            DocumentSaveResult::Saved { epoch, location } => {
                                self.local_saved_epochs.insert(identity.document, *epoch);
                                if *location == SaveLocation::Host {
                                    self.host_confirmed_epochs.insert(identity.document, *epoch);
                                }
                            }
                            DocumentSaveResult::SavedLocalHostPending { epoch, .. } => {
                                self.local_saved_epochs.insert(identity.document, *epoch);
                            }
                            _ => {}
                        }
                    }
                    let mut reply = save_reply(result, &registered.display_path);
                    if registered.remote {
                        if let AppReply::Saved(save) = &mut reply {
                            if save.state == "saved_local" {
                                save.state = "sending".into();
                                save.message = Some(
                                    "The local save is durable; host confirmation is pending."
                                        .into(),
                                );
                                self.remote_save_states
                                    .insert(identity.document, "sending".into());
                            }
                        }
                    }
                    if matches!(
                        &reply,
                        AppReply::Saved(SaveResult {
                            state,
                            outcome_unknown: false,
                            ..
                        }) if state == "saved_local" || state == "saved_host" || state == "sending"
                    ) {
                        self.pending_web_edits.remove(&identity.document);
                    }
                    reply
                }
                AppCommand::ResolveConflict {
                    expected_epoch,
                    decision,
                    observed_version,
                    action,
                } => {
                    if action == "overwrite" {
                        let result = bridge.overwrite(
                            DocumentOverwrite {
                                document: identity.document,
                                expected_epoch: EditEpoch(expected_epoch),
                                operation: EditOperationId(
                                    operation.unwrap_or_else(|| self.next_operation()),
                                ),
                                decision: OverwriteDecisionId(decision),
                            },
                            ctx,
                        );
                        if let Some(DocumentSaveResult::Saved { epoch, location }) = result.as_ref()
                        {
                            self.local_saved_epochs.insert(identity.document, *epoch);
                            if *location == SaveLocation::Host {
                                self.host_confirmed_epochs.insert(identity.document, *epoch);
                            }
                        }
                        let mut reply = save_reply(result, &registered.display_path);
                        if registered.remote {
                            if let AppReply::Saved(save) = &mut reply {
                                if save.state == "saved_local" {
                                    save.state = "sending".into();
                                    save.message = Some(
                                        "The local save is durable; host confirmation is pending."
                                            .into(),
                                    );
                                    self.remote_save_states
                                        .insert(identity.document, "sending".into());
                                }
                            }
                        }
                        if matches!(
                            &reply,
                            AppReply::Saved(SaveResult {
                                state,
                                outcome_unknown: false,
                                ..
                            }) if state == "saved_local" || state == "saved_host" || state == "sending"
                        ) {
                            self.pending_web_edits.remove(&identity.document);
                        }
                        let _ = observed_version;
                        reply
                    } else {
                        AppReply::Saved(SaveResult {
                            state: "unsaved".into(),
                            epoch: expected_epoch,
                            message: Some("The version-bound overwrite was not applied.".into()),
                            outcome_unknown: false,
                            conflict: None,
                        })
                    }
                }
                AppCommand::Refresh { preview_generation } => {
                    let refreshed = registered.clone();
                    let snapshot = bridge.snapshot(identity.document);
                    if let Some(snapshot) = snapshot.as_ref() {
                        let remote =
                            remote_assets_for(&refreshed, bridge, &self.local_previews, ctx);
                        self.refresh_text_preview(&refreshed, snapshot, true, remote, ctx);
                    } else if matches!(
                        refreshed.kind,
                        DocumentKind::Pdf
                            | DocumentKind::Image
                            | DocumentKind::Audio
                            | DocumentKind::Video
                    ) {
                        let remote = if refreshed.remote {
                            self.local_previews
                                .get(&identity.document)
                                .and_then(|preview| {
                                    bridge.prepare_remote_preview(
                                        &preview.path,
                                        identity.document.id.0,
                                        std::sync::Arc::clone(&preview.cancelled),
                                    )
                                })
                        } else {
                            None
                        };
                        match remote {
                            Some(Err(message)) => ctx.notify(message),
                            Some(Ok(remote)) => {
                                self.refresh_binary_source(&refreshed, Some(remote), ctx)
                            }
                            None if refreshed.remote => {
                                ctx.notify("The remote workspace is closed.")
                            }
                            None => self.refresh_binary_source(&refreshed, None, ctx),
                        }
                    }
                    let _ = preview_generation;
                    self.document_reply(&refreshed, snapshot, ctx)
                }
                AppCommand::SessionClosed => {
                    self.sessions.remove(&context.session);
                    if !self
                        .sessions
                        .values()
                        .any(|open| *open == identity.document)
                    {
                        bridge.revoke(identity.document);
                        self.unregister_document(identity.document);
                    }
                    AppReply::Closed
                }
            };
            let _ = request.respond(reply);
        }
        handled
    }

    fn document_reply(
        &mut self,
        registered: &RegisteredDocument,
        snapshot: Option<DocumentSnapshot>,
        _ctx: &mut Ctx,
    ) -> AppReply {
        let text_kind = matches!(registered.kind, DocumentKind::Markdown | DocumentKind::Html);
        if text_kind && snapshot.is_none() {
            return AppReply::Closed;
        }
        let current = self
            .documents
            .get(&registered.identity.document)
            .unwrap_or(registered);
        let (epoch, text, dirty_snapshot) = snapshot
            .map(|snapshot| (snapshot.epoch.0, Some(snapshot.text), snapshot.dirty))
            .unwrap_or((0, None, false));
        if !dirty_snapshot {
            self.pending_web_edits.remove(&registered.identity.document);
        }
        let dirty = dirty_snapshot;
        if !dirty {
            self.local_saved_epochs
                .insert(registered.identity.document, EditEpoch(epoch));
        }
        let save_state = if dirty {
            "unsaved"
        } else if registered.remote {
            let remote_state = self
                .remote_save_states
                .get(&registered.identity.document)
                .map(String::as_str)
                .unwrap_or("saved_local");
            let confirmed_epoch = self
                .host_confirmed_epochs
                .get(&registered.identity.document)
                .map_or(0, |epoch| epoch.0);
            if remote_state == "saved_host" && confirmed_epoch < epoch {
                "sending"
            } else {
                remote_state
            }
        } else {
            "saved_local"
        };
        AppReply::Document(DocumentModel {
            epoch,
            preview_generation: current.preview_generation,
            kind: current.kind.clone(),
            title: current.title.clone(),
            display_path: current.display_path.clone(),
            workspace: current.workspace_label.clone(),
            location: current.location_label.clone(),
            text,
            preview_url: current.preview_url.clone(),
            dirty,
            save_state: save_state.into(),
            local_saved_epoch: self
                .local_saved_epochs
                .get(&registered.identity.document)
                .map(|epoch| epoch.0),
            host_confirmed_epoch: self
                .host_confirmed_epochs
                .get(&registered.identity.document)
                .map(|epoch| epoch.0),
            resources: current.resources.clone(),
        })
    }

    fn allocate_preview_job(&mut self, document: DocumentRef, requested_epoch: u64) -> u64 {
        let generation = self
            .preview_job_high_water
            .entry(document)
            .and_modify(|generation| *generation = generation.saturating_add(1))
            .or_insert(1);
        let generation = *generation;
        self.preview_jobs.insert(
            document,
            PreviewJob {
                generation,
                requested_epoch,
            },
        );
        generation
    }

    #[cfg(test)]
    pub(crate) fn insert_pending_open_for_test(
        &mut self,
        document: DocumentRef,
        cancelled: std::sync::Arc<AtomicBool>,
    ) {
        self.pending_opens.insert(document, cancelled);
    }

    #[cfg(test)]
    pub(crate) fn preview_job_generation_for_test(
        &mut self,
        document: DocumentRef,
        requested_epoch: u64,
    ) -> u64 {
        self.allocate_preview_job(document, requested_epoch)
    }

    #[cfg(test)]
    pub(crate) fn complete_preview_job_for_test(&mut self, document: DocumentRef) {
        self.preview_jobs.remove(&document);
    }

    fn refresh_binary_source(
        &mut self,
        registered: &RegisteredDocument,
        remote: Option<RemotePreviewPrepared>,
        ctx: &mut Ctx,
    ) {
        let Some(preview) = self.local_previews.get(&registered.identity.document) else {
            return;
        };
        let Ok(work_permit) = PreviewWorkPermit::acquire() else {
            ctx.notify("Too many preview jobs are running; try Refresh again.");
            return;
        };
        let document = registered.identity.document;
        let workspace_root = preview.workspace_root.clone();
        let path = preview.path.clone();
        let source_kind = preview.source_kind;
        let control_origin = preview.control_origin.clone();
        let profile = preview.profile;
        let rendered_epoch = preview.rendered_epoch.saturating_add(1);
        let generation = self.allocate_preview_job(document, rendered_epoch);
        let sender = self.preview_sender.clone();
        std::thread::spawn(move || {
            let _work_permit = work_permit;
            let result = (|| {
                let (bytes, remote) = match remote {
                    Some(remote) => {
                        let bytes = remote
                            .source_reader
                            .read_frozen(&remote.root_path, PREVIEW_SOURCE_LIMIT)
                            .map_err(|error| error.to_string())?;
                        (bytes, Some(remote))
                    }
                    None => (read_local_preview_source(&workspace_root, &path)?, None),
                };
                if let Some(remote) = remote {
                    asset_wiring::prepare_preview_replacement(asset_wiring::PreviewInput {
                        source_reader: remote.source_reader,
                        platform: remote.platform,
                        approved_parent: remote.approved_parent,
                        name: &remote.name,
                        source: &bytes,
                        source_kind,
                        control_origin: &control_origin,
                        profile,
                    })
                } else {
                    asset_wiring::prepare_local_preview_replacement(
                        &workspace_root,
                        &path,
                        &bytes,
                        source_kind,
                        &control_origin,
                        profile,
                    )
                }
            })();
            let _ = sender.send(PreviewCompletion {
                document,
                generation,
                rendered_epoch,
                result,
            });
        });
    }

    fn refresh_text_preview(
        &mut self,
        registered: &RegisteredDocument,
        snapshot: &DocumentSnapshot,
        force: bool,
        remote: Option<Result<RemoteAssetPrepared, String>>,
        ctx: &mut Ctx,
    ) {
        let remote = match remote {
            Some(Ok(remote)) => Some(remote),
            Some(Err(message)) => {
                ctx.notify(message);
                return;
            }
            None => None,
        };
        let Some(preview) = self.local_previews.get(&registered.identity.document) else {
            return;
        };
        if !force && preview.rendered_epoch == snapshot.epoch.0 {
            return;
        }
        let document = registered.identity.document;
        if !force
            && self
                .preview_jobs
                .get(&document)
                .is_some_and(|job| job.requested_epoch >= snapshot.epoch.0)
        {
            return;
        }
        let workspace_root = preview.workspace_root.clone();
        let path = preview.path.clone();
        let source_kind = preview.source_kind;
        let control_origin = preview.control_origin.clone();
        let profile = preview.profile;
        let Ok(work_permit) = PreviewWorkPermit::acquire() else {
            return;
        };
        let generation = self.allocate_preview_job(document, snapshot.epoch.0);
        let sender = self.preview_sender.clone();
        let source = snapshot.text.clone().into_bytes();
        let rendered_epoch = snapshot.epoch.0;
        std::thread::spawn(move || {
            let _work_permit = work_permit;
            let result = if let Some(remote) = remote {
                asset_wiring::prepare_preview_replacement(asset_wiring::PreviewInput {
                    source_reader: remote.source_reader,
                    platform: remote.platform,
                    approved_parent: remote.approved_parent,
                    name: &remote.name,
                    source: &source,
                    source_kind,
                    control_origin: &control_origin,
                    profile,
                })
            } else {
                asset_wiring::prepare_local_preview_replacement(
                    &workspace_root,
                    &path,
                    &source,
                    source_kind,
                    &control_origin,
                    profile,
                )
            };
            let _ = sender.send(PreviewCompletion {
                document,
                generation,
                rendered_epoch,
                result,
            });
        });
        let _ = ctx;
    }

    pub(crate) fn register_local_preview(&mut self, document: DocumentRef, preview: LocalPreview) {
        self.local_previews.insert(document, preview);
    }

    pub fn control_origin(&mut self) -> Result<String, String> {
        self.ensure_service()?;
        let address = self
            .service
            .as_ref()
            .expect("service was started")
            .control_addr();
        Ok(format!("http://{address}"))
    }

    fn next_operation(&mut self) -> u64 {
        self.next_operation = self.next_operation.wrapping_add(1).max(1);
        self.next_operation
    }

    fn operation_number(&mut self, operation: &OperationId) -> u64 {
        // The HTTP layer already deduplicates the full opaque operation ID. A deterministic hash
        // preserves that identity at the editor seam without exposing browser strings to panes.
        let mut value = 0xcbf29ce484222325_u64;
        for byte in operation.0.as_bytes() {
            value ^= u64::from(*byte);
            value = value.wrapping_mul(0x100000001b3);
        }
        if value == 0 {
            self.next_operation()
        } else {
            value
        }
    }
}

fn remote_assets_for<B: DocumentBridge>(
    registered: &RegisteredDocument,
    bridge: &mut B,
    previews: &HashMap<DocumentRef, LocalPreview>,
    ctx: &mut Ctx,
) -> Option<Result<RemoteAssetPrepared, String>> {
    if !registered.remote {
        return None;
    }
    let preview = match previews.get(&registered.identity.document) {
        Some(preview) => preview,
        None => return Some(Err("The remote preview source is unavailable.".into())),
    };
    let result = match bridge.prepare_remote_assets(
        &preview.path,
        registered.identity.document.id.0,
        std::sync::Arc::clone(&preview.cancelled),
    ) {
        Some(result) => result,
        None => Err("The remote workspace is closed.".into()),
    };
    let _ = ctx;
    Some(result)
}

impl crate::app::App {
    pub(crate) fn preview_web_command(&mut self, args: &[String]) -> Result<(), String> {
        let workspace = WorkspaceGeneration(self.workspace_generation);
        if self.file_web.workspace() != workspace {
            self.file_web.switch_workspace(workspace);
        }
        let path = if args.is_empty() {
            self.panes
                .get(&self.focused_id())
                .and_then(|pane| pane.active_file().map(|(path, _)| path))
                .ok_or_else(|| "focus a file or give its path".to_string())?
        } else {
            let path = std::path::PathBuf::from(args.join(" "));
            if path.is_absolute() {
                path
            } else {
                self.files_root().join(path)
            }
        };
        let remote = self.remote.workspace.is_some();
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if is_office_extension(&extension) {
            return Err(robotou_core::t!(
                "Office files are not supported by web preview yet."
            ));
        }
        let kind = document_kind(&extension);
        if matches!(kind, DocumentKind::Unsupported) {
            return Err("This file type is not supported by the web preview.".into());
        }
        let text_kind = matches!(kind, DocumentKind::Markdown | DocumentKind::Html);
        let document = self.file_web.issue_document();
        let (epoch, source) = if text_kind {
            self.open_file(path.clone());
            if remote
                && !self
                    .panes
                    .values()
                    .any(|pane| pane.open_file_text(&path).is_some())
            {
                self.pending_web_previews
                    .insert(path.clone(), self.workspace_generation);
                self.notify("Fetching the host file before opening its web preview…");
                return Ok(());
            }
            let snapshot = open_editor_document(&mut self.panes, document, &path)?;
            (snapshot.epoch.0, Some(snapshot.text.into_bytes()))
        } else {
            (0, None)
        };
        let source_kind = preview_asset_kind(&kind);
        let profile = if matches!(kind, DocumentKind::Pdf) {
            super::content::OriginProfile::PdfOnly
        } else {
            super::content::OriginProfile::ActiveContent
        };
        let setup = (|| {
            let remote_source = if remote {
                Some(self.issue_file_web_preview_permit(document.id.0, &path)?)
            } else {
                None
            };
            let control_origin = self.file_web.control_origin()?;
            let work_permit = PreviewWorkPermit::acquire()?;
            Ok::<_, String>((remote_source, control_origin, work_permit))
        })();
        let (remote_source, control_origin, work_permit) = match setup {
            Ok(setup) => setup,
            Err(error) => {
                if text_kind {
                    for pane in self.panes.values_mut() {
                        pane.revoke_web_document(document);
                    }
                }
                return Err(error);
            }
        };
        let workspace_root = self.files_root();
        let identity = DocumentIdentity {
            document,
            workspace: WorkspaceGeneration(self.workspace_generation),
        };
        let title = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let registered = RegisteredDocument {
            identity,
            kind: kind.clone(),
            title,
            display_path: path.display().to_string(),
            workspace_label: self.session_name.clone(),
            location_label: if remote {
                robotou_core::t!("Host workspace")
            } else {
                robotou_core::t!("This machine")
            },
            preview_url: None,
            preview_generation: epoch.max(1),
            resources: ResourceReport {
                allowed: 0,
                blocked: 0,
                details: Vec::new(),
            },
            remote,
        };
        let sender = self.file_web.open_sender.clone();
        let lifecycle_generation = self.file_web.lifecycle_generation;
        let cancelled = std::sync::Arc::new(AtomicBool::new(false));
        self.file_web.register_document(registered.clone());
        self.file_web
            .pending_opens
            .insert(document, std::sync::Arc::clone(&cancelled));
        let worker_path = path.clone();
        let worker_root = workspace_root.clone();
        let worker_origin = control_origin.clone();
        std::thread::spawn(move || {
            let _work_permit = work_permit;
            let result = (|| {
                let (source, remote_input) = match (source, remote_source) {
                    (source, Some((permit, rel, platform))) => {
                        let scoped = robotou_core::scoped_fs::ScopedPath::parse(
                            Path::new(rel.as_str()),
                            platform,
                        )
                        .map_err(|error| format!("invalid host preview path: {error}"))?;
                        let source = match source {
                            Some(source) => source,
                            None => {
                                let read = permit.read(&scoped, PREVIEW_SOURCE_LIMIT as u64)?;
                                let _authoritative_root_version = read.version;
                                read.bytes
                            }
                        };
                        let parent = rel
                            .as_str()
                            .rsplit_once('/')
                            .map_or("", |(parent, _)| parent);
                        let approved_parent =
                            robotou_core::scoped_fs::ScopedPath::parse(Path::new(parent), platform)
                                .map_err(|error| format!("invalid host preview parent: {error}"))?;
                        (
                            source,
                            Some((
                                std::sync::Arc::new(RemotePreviewSource {
                                    permit,
                                    cancelled: std::sync::Arc::clone(&cancelled),
                                })
                                    as std::sync::Arc<dyn super::assets::FrozenAssetSource>,
                                platform,
                                approved_parent,
                                rel.as_str()
                                    .rsplit_once('/')
                                    .map_or(rel.as_str(), |(_, name)| name)
                                    .to_string(),
                            )),
                        )
                    }
                    (Some(source), None) => (source, None),
                    (None, None) => (read_local_preview_source(&worker_root, &worker_path)?, None),
                };
                if matches!(kind, DocumentKind::Pdf) && !source.starts_with(b"%PDF-") {
                    return Err("The file does not have a PDF signature.".into());
                }
                let preview_bytes = source;
                if let Some((source_reader, platform, approved_parent, name)) = remote_input {
                    asset_wiring::prepare_preview(asset_wiring::PreviewInput {
                        source_reader,
                        platform,
                        approved_parent,
                        name: &name,
                        source: &preview_bytes,
                        source_kind,
                        control_origin: &worker_origin,
                        profile,
                    })
                } else {
                    asset_wiring::prepare_local_preview(
                        &worker_root,
                        &worker_path,
                        &preview_bytes,
                        source_kind,
                        &worker_origin,
                        profile,
                    )
                }
            })();
            let _ = sender.send(OpenCompletion {
                lifecycle_generation,
                cancelled,
                registered,
                workspace_root: worker_root,
                path: worker_path,
                source_kind,
                profile,
                control_origin: worker_origin,
                rendered_epoch: epoch,
                result,
            });
        });
        self.notify("Preparing isolated web preview…");
        Ok(())
    }
}

struct RemotePreviewSource {
    permit: crate::remote_file_ops::FileWebPreviewPermit,
    cancelled: std::sync::Arc<AtomicBool>,
}

impl super::assets::FrozenAssetSource for RemotePreviewSource {
    fn read_frozen(
        &self,
        path: &robotou_core::scoped_fs::ScopedPath,
        limit: usize,
    ) -> Result<Vec<u8>, super::assets::AssetError> {
        if self.cancelled.load(Ordering::Acquire) {
            self.permit.revoke();
            return Err(super::assets::AssetError::Revoked);
        }
        let read = self
            .permit
            .read(path, limit as u64)
            .map_err(super::assets::AssetError::Source)?;
        if self.cancelled.load(Ordering::Acquire) {
            self.permit.revoke();
            return Err(super::assets::AssetError::Revoked);
        }
        Ok(read.bytes)
    }
}

fn read_local_preview_source(workspace_root: &Path, path: &Path) -> Result<Vec<u8>, String> {
    let relative = path
        .strip_prefix(workspace_root)
        .map_err(|_| "preview file is outside the workspace".to_string())?;
    let scoped = robotou_core::scoped_fs::ScopedPath::parse(
        relative,
        if cfg!(windows) {
            robotou_core::scoped_fs::EndpointPlatform::Windows
        } else {
            robotou_core::scoped_fs::EndpointPlatform::Unix
        },
    )
    .map_err(|error| format!("invalid preview path: {error}"))?;
    robotou_core::scoped_fs::ScopedRoot::open(workspace_root)
        .map_err(|error| format!("cannot confine preview source: {error}"))?
        .read(&scoped, PREVIEW_SOURCE_LIMIT)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))
}

fn document_kind(extension: &str) -> DocumentKind {
    match extension {
        "md" | "markdown" => DocumentKind::Markdown,
        "html" | "htm" => DocumentKind::Html,
        "pdf" => DocumentKind::Pdf,
        "png" | "jpg" | "jpeg" | "gif" | "webp" => DocumentKind::Image,
        "mp3" | "wav" | "ogg" | "flac" => DocumentKind::Audio,
        "mp4" | "webm" | "ogv" => DocumentKind::Video,
        _ => DocumentKind::Unsupported,
    }
}

fn is_office_extension(extension: &str) -> bool {
    matches!(
        extension,
        "doc" | "docx" | "odt" | "ods" | "odp" | "ppt" | "pptx" | "xls" | "xlsx"
    )
}

fn preview_asset_kind(kind: &DocumentKind) -> super::assets::AssetKind {
    match kind {
        DocumentKind::Markdown => super::assets::AssetKind::Markdown,
        DocumentKind::Html => super::assets::AssetKind::Html,
        DocumentKind::Pdf => super::assets::AssetKind::Pdf,
        DocumentKind::Image => super::assets::AssetKind::Image,
        DocumentKind::Audio => super::assets::AssetKind::Audio,
        DocumentKind::Video => super::assets::AssetKind::Video,
        DocumentKind::Unsupported => super::assets::AssetKind::Text,
    }
}

fn save_reply(result: Option<DocumentSaveResult>, path: &str) -> AppReply {
    let plain = |state: &str, epoch: EditEpoch, message: Option<String>, unknown| {
        AppReply::Saved(SaveResult {
            state: state.into(),
            epoch: epoch.0,
            message,
            outcome_unknown: unknown,
            conflict: None,
        })
    };
    match result {
        Some(DocumentSaveResult::Saved { epoch, location }) => plain(
            match location {
                SaveLocation::Local => "saved_local",
                SaveLocation::Host => "saved_host",
            },
            epoch,
            None,
            false,
        ),
        Some(DocumentSaveResult::SavedLocalHostPending { epoch, message }) => {
            plain("sending", epoch, Some(message), false)
        }
        Some(DocumentSaveResult::Stale { actual, .. }) => plain(
            "stale",
            actual,
            Some("The editor changed. Both versions are kept for review.".into()),
            false,
        ),
        Some(DocumentSaveResult::Conflict {
            epoch,
            message,
            decision,
            observed_version,
            ..
        }) => AppReply::Saved(SaveResult {
            state: "conflict".into(),
            epoch: epoch.0,
            message: Some(message.clone()),
            outcome_unknown: false,
            conflict: Some(SaveConflict {
                id: decision.0.to_string(),
                path: path.into(),
                observed_version: observed_version.clone(),
                observed_version_label: observed_version,
                message,
            }),
        }),
        Some(DocumentSaveResult::IoFailure {
            epoch,
            stage,
            message,
        }) => plain(
            match stage {
                SaveStage::Local => "local_error",
                SaveStage::Host => "offline",
            },
            epoch,
            Some(message),
            false,
        ),
        Some(DocumentSaveResult::OutcomeUnknown { epoch, message, .. }) => {
            plain("unknown", epoch, Some(message), true)
        }
        Some(DocumentSaveResult::Closed) | None => AppReply::Closed,
    }
}

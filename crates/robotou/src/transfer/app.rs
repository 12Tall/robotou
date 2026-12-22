pub(crate) mod relay;

use super::destination::{plan_destinations, DestinationMode};
use super::inventory::{
    build_inventory, InventoryLimits, InventoryListing, InventorySource, ListIssue,
};
use super::local::LocalEndpoint;
use super::progress::{Cancellation, TransferProgress};
use super::runner::{
    run_transfer, CommitResult, CreateDirResult, ExistingEntry, RunnerConfig, TransferEndpoint,
};
use super::{EntrySnapshot, EntryType, RootSpec, TransferError};
use crate::app::App;
use crate::remote_file_ops::{
    RemoteTransferCompletion, RemoteTransferRef, RemoteTransferRequest, RemoteTransferResult,
};
use crate::transfer_confirm::{TransferConfirmState, TransferConflictDetails};
use robotou_core::jobs::{Job, Unit};
use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};
use robotou_core::workspace_fs::RelPath;
use robotou_core::{
    Ctx, TransferConflict, TransferConflictDecision, TransferConflictReply, TransferCounts,
    TransferDestinationIntent, TransferJobGeneration, TransferJobId, TransferJobRef,
    TransferOperation, TransferPaneEvent, TransferPath, TransferPhase, TransferRequest,
    TransferStatus, TransferTargetVersion,
};
use robotou_remote::{
    Fetched, ScopedEntryKind, ScopedError, ScopedIssueKind, ScopedListItem, ScopedMetadata,
};
use std::path::{Component, Path, PathBuf};
#[cfg(windows)]
use std::path::{Prefix, PrefixComponent};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, RwLock};
use std::thread;

const FILE_LIMIT: u64 = 256 * 1024 * 1024;
const LIST_LIMIT: usize = 100_000;

pub(crate) struct TransferCoordinator {
    next_job: u64,
    inbox: Option<relay::Inbox>,
    active: Option<ActiveTransfer>,
    last_finished: Option<Arc<TransferStatus>>,
}

struct ActiveTransfer {
    staging: Option<tempfile::TempDir>,
    relay: Option<relay::Relay>,
    job: TransferJobRef,
    workspace_generation: u64,
    cancellation: Arc<Cancellation>,
    ui_job: Job,
    events: Receiver<WorkerEvent>,
    remote_requests: Option<Receiver<RemoteCall>>,
    remote_pending: Vec<PendingRemote>,
    conflict_reply: Option<Sender<TransferConflictReply>>,
    conflict: Option<robotou_core::TransferConflictRef>,
    local_reservations: Vec<LocalReservation>,
    dynamic_local_protected: Arc<RwLock<Vec<PathBuf>>>,
}

#[derive(Clone)]
struct LocalReservation {
    path: PathBuf,
    subtree: bool,
}

impl LocalReservation {
    fn overlaps(&self, path: &Path) -> bool {
        let path = normalize_local_reservation(path);
        local_paths_equal(&self.path, &path)
            || (self.subtree && local_path_starts_with(&path, &self.path))
            || local_path_starts_with(&self.path, &path)
    }
}

struct PendingRemote {
    operation: RemoteTransferRef,
    reply: Sender<Result<RemoteTransferResult, String>>,
}

struct RemoteJob {
    calls: Sender<RemoteCall>,
    relay: Option<relay::Relay>,
}

struct RemoteCall {
    operation: RemoteTransferRef,
    request: RemoteTransferRequest,
    reply: Sender<Result<RemoteTransferResult, String>>,
}

enum WorkerEvent {
    Status(TransferStatus),
    Conflict {
        conflict: Arc<TransferConflict>,
        details: TransferConflictDetails,
        reply: Sender<TransferConflictReply>,
    },
    Finished(TransferStatus),
}

impl Default for TransferCoordinator {
    fn default() -> Self {
        Self {
            next_job: 1,
            inbox: None,
            active: None,
            last_finished: None,
        }
    }
}

impl TransferCoordinator {
    pub(crate) fn active(&self) -> bool {
        self.active.is_some()
    }

    fn start(&mut self, request: TransferRequest, app: &mut App, relay: Option<relay::Relay>) {
        let request_id = request.id;
        let reject = |app: &mut App, message: String| {
            app.deliver_transfer_event(TransferPaneEvent::Rejected {
                request: request_id,
                message,
            });
        };
        if self.active.is_some() {
            reject(app, robotou_core::t!("another transfer is still running"));
            return;
        }
        let approved = match (&request.operation, &relay) {
            (TransferOperation::RemoteCopy { sources, .. }, Some(route)) => {
                route.current(app)
                    && *sources == route.source.paths
                    && request.collision_policy == robotou_core::TransferCollisionPolicy::Ask
            }
            (TransferOperation::RemoteCopy { .. }, None) | (_, Some(_)) => false,
            (_, None) => true,
        };
        if !approved || request.workspace_generation != app.workspace_generation {
            reject(
                app,
                robotou_core::t!("the selected entries changed; open the prompt again"),
            );
            return;
        }

        if let TransferOperation::Download { destination, .. } = &request.operation {
            if local_destination_is_private(app, destination) {
                reject(
                    app,
                    robotou_core::t!(
                        "the transfer destination overlaps robotou private data/cache"
                    ),
                );
                return;
            }
        }
        let protected_workspace = match protected_workspace_paths(app) {
            Ok(paths) => paths,
            Err(error) => {
                reject(app, error.to_string());
                return;
            }
        };
        let protected_local = app.unsaved_paths();
        app.local_publication_gate
            .synchronize_dirty(protected_local.iter().map(PathBuf::as_path));
        let dynamic_local_protected = Arc::new(RwLock::new(
            protected_local
                .iter()
                .map(|path| normalize_local_reservation(path))
                .collect(),
        ));
        let private_local = local_private_roots(app);
        let workspace_root = app.files_root();
        let local_reservations =
            request_local_reservations(&request, &workspace_root, app.remote.workspace.is_none());

        let job = TransferJobRef {
            id: TransferJobId(self.next_job),
            generation: TransferJobGeneration(1),
        };
        self.next_job = self.next_job.wrapping_add(1).max(1);
        let cancellation = Arc::new(Cancellation::default());
        let ui_job = Job::with_cancel(robotou_core::t!("copying files"), cancellation.flag());
        ui_job.phase(robotou_core::t!("scanning transfer"));
        app.add_job(ui_job.watch());
        let (event_tx, event_rx) = mpsc::channel();
        let remote = app.remote.workspace.is_some();
        let (remote_tx, remote_rx) = if remote {
            let (tx, rx) = mpsc::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let workspace_generation = app.workspace_generation;
        let publication_gate = app.local_publication_gate.clone();
        let worker_cancel = Arc::clone(&cancellation);
        let worker_dynamic_protected = Arc::clone(&dynamic_local_protected);
        let remote_tx = remote_tx.map(|calls| RemoteJob {
            calls,
            relay: relay.clone(),
        });
        thread::spawn(move || {
            run_job(
                request,
                job,
                workspace_generation,
                workspace_root,
                protected_workspace,
                protected_local,
                worker_dynamic_protected,
                publication_gate,
                private_local,
                remote_tx,
                worker_cancel,
                event_tx,
            );
        });
        self.active = Some(ActiveTransfer {
            staging: None,
            relay,
            job,
            workspace_generation,
            cancellation,
            ui_job,
            events: event_rx,
            remote_requests: remote_rx,
            remote_pending: Vec::new(),
            conflict_reply: None,
            conflict: None,
            local_reservations,
            dynamic_local_protected,
        });
        app.deliver_transfer_event(TransferPaneEvent::Started {
            request: request_id,
            job,
        });
    }

    fn cancel(&mut self, job: TransferJobRef) {
        let Some(active) = self.active.as_mut().filter(|active| active.job == job) else {
            return;
        };
        active.cancellation.request();
        if let (Some(reply), Some(conflict)) =
            (active.conflict_reply.take(), active.conflict.take())
        {
            let _ = reply.send(TransferConflictReply {
                job,
                conflict,
                decision: TransferConflictDecision::Cancel,
                apply_to_all: false,
            });
        }
    }

    fn answer(&mut self, reply: TransferConflictReply) {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.job == reply.job && active.conflict == Some(reply.conflict))
        else {
            return;
        };
        if let Some(tx) = active.conflict_reply.take() {
            active.conflict = None;
            let _ = tx.send(reply);
        }
    }

    fn poll(&mut self, app: &mut App) -> bool {
        let mut changed = self.poll_source(app);
        let Some(mut active) = self.active.take() else {
            let completions = app.take_remote_transfer_completions();
            changed |= !completions.is_empty();
            for completion in completions {
                app.finish_remote_transfer(&completion);
            }
            return changed;
        };
        let unsaved = app.unsaved_paths();
        app.local_publication_gate
            .synchronize_dirty(unsaved.iter().map(PathBuf::as_path));
        if let Ok(mut protected) = active.dynamic_local_protected.write() {
            *protected = unsaved
                .into_iter()
                .map(|path| normalize_local_reservation(&path))
                .collect();
        }

        let stale_workspace = active.workspace_generation != app.workspace_generation
            || active
                .relay
                .as_ref()
                .is_some_and(|route| !route.current(app));
        let cancelled = active.cancellation.requested();
        if stale_workspace || cancelled {
            active.cancellation.request();
            if let (Some(reply), Some(conflict)) =
                (active.conflict_reply.take(), active.conflict.take())
            {
                let _ = reply.send(TransferConflictReply {
                    job: active.job,
                    conflict,
                    decision: TransferConflictDecision::Cancel,
                    apply_to_all: false,
                });
                if matches!(app.mode, crate::modes::Mode::TransferConfirm(_)) {
                    app.mode = crate::modes::Mode::Normal;
                }
                changed = true;
            }
        }

        if let Some(requests) = &active.remote_requests {
            while let Ok(call) = requests.try_recv() {
                if stale_workspace || cancelled {
                    let _ = call.reply.send(Err(if stale_workspace {
                        robotou_core::t!("the remote workspace changed during the transfer")
                    } else {
                        robotou_core::t!("the transfer was cancelled")
                    }));
                    changed = true;
                    continue;
                }
                let operation = call.operation;
                let admitted = active
                    .relay
                    .as_ref()
                    .map_or(Ok(()), |route| route.admit(app, &call.request));
                match admitted.and_then(|()| app.start_remote_transfer(operation, call.request)) {
                    Ok(()) => active.remote_pending.push(PendingRemote {
                        operation,
                        reply: call.reply,
                    }),
                    Err(error) => {
                        let _ = call.reply.send(Err(error));
                    }
                }
                changed = true;
            }
        }

        for completion in app.take_remote_transfer_completions() {
            reconcile_remote_completion(app, &mut active, completion);
            changed = true;
        }

        let mut finished = false;
        loop {
            match active.events.try_recv() {
                Ok(WorkerEvent::Status(status)) => {
                    if status.job == active.job {
                        active.ui_job.phase(match status.phase {
                            TransferPhase::Scanning => robotou_core::t!("scanning transfer"),
                            TransferPhase::Stopping => robotou_core::t!("stopping transfer"),
                            TransferPhase::AwaitingConflict => {
                                robotou_core::t!("waiting for conflict decision")
                            }
                            _ => status
                                .current
                                .as_ref()
                                .map(display_transfer_path)
                                .unwrap_or_else(|| robotou_core::t!("copying files")),
                        });
                        let done = status
                            .counts
                            .copied
                            .saturating_add(status.counts.skipped)
                            .saturating_add(status.counts.failed)
                            .saturating_add(status.counts.outcome_unknown);
                        if let Some(total_bytes) = status.total_bytes.filter(|total| *total > 0) {
                            active.ui_job.progress(
                                status.completed_bytes,
                                Some(total_bytes),
                                Unit::Bytes,
                            );
                        } else {
                            active
                                .ui_job
                                .progress(done, Some(status.counts.total), Unit::Items);
                        }
                        app.deliver_transfer_event(TransferPaneEvent::Status(Arc::new(status)));
                        changed = true;
                    }
                }
                Ok(WorkerEvent::Conflict {
                    conflict,
                    details,
                    reply,
                }) => {
                    if conflict.job != active.job || active.cancellation.requested() {
                        let _ = reply.send(TransferConflictReply {
                            job: conflict.job,
                            conflict: conflict.conflict,
                            decision: TransferConflictDecision::Cancel,
                            apply_to_all: false,
                        });
                        continue;
                    }
                    active.conflict = Some(conflict.conflict);
                    active.conflict_reply = Some(reply);
                    app.deliver_transfer_event(TransferPaneEvent::Conflict(Arc::clone(&conflict)));
                    app.mode = crate::modes::Mode::TransferConfirm(TransferConfirmState::new(
                        conflict, details,
                    ));
                    changed = true;
                }
                Ok(WorkerEvent::Finished(status)) => {
                    if status.job == active.job {
                        if matches!(app.mode, crate::modes::Mode::TransferConfirm(_)) {
                            app.mode = crate::modes::Mode::Normal;
                        }
                        let status = Arc::new(status);
                        self.last_finished = Some(Arc::clone(&status));
                        app.notify(status.message.clone().unwrap_or_else(|| {
                            robotou_core::t!(
                                "transfer finished: {copied} copied, {skipped} skipped, {failed} failed, {not_started} not started, {unknown} outcome unknown",
                                copied = status.counts.copied,
                                skipped = status.counts.skipped,
                                failed = status.counts.failed,
                                not_started = status.counts.not_started,
                                unknown = status.counts.outcome_unknown
                            )
                        }));
                        app.deliver_transfer_event(TransferPaneEvent::Finished(status));
                    }
                    finished = true;
                    changed = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    finished = true;
                    changed = true;
                    break;
                }
            }
        }

        if !finished {
            self.active = Some(active);
        } else {
            for pending in active.remote_pending.drain(..) {
                let _ = pending.reply.send(Err(
                    "transfer ended before the host operation completed".into(),
                ));
            }
        }
        changed
    }
}

fn reconcile_remote_completion(
    app: &mut App,
    active: &mut ActiveTransfer,
    completion: RemoteTransferCompletion,
) {
    let position = active
        .remote_pending
        .iter()
        .position(|pending| pending.operation == completion.operation);
    let valid = completion.operation.workspace_generation == active.workspace_generation
        && completion.operation.job == active.job;
    app.finish_remote_transfer(&completion);
    if let Some(index) = position {
        let pending = active.remote_pending.remove(index);
        if valid {
            let _ = pending.reply.send(Ok(completion.result));
        } else {
            let _ = pending.reply.send(Err("stale host transfer answer".into()));
        }
    }
}

impl App {
    pub(crate) fn import_staged(
        &mut self,
        temp: tempfile::TempDir,
        source: PathBuf,
        destination: RelPath,
    ) {
        if self.transfer_running() {
            return self.notify(robotou_core::t!("another transfer is still running"));
        }
        let Some(pane) = self.panes.get_mut(&self.docks.files).and_then(|pane| {
            (pane.as_mut() as &mut dyn std::any::Any).downcast_mut::<robotou_files::FilesPane>()
        }) else {
            return self.notify(robotou_core::t!("Select a destination folder."));
        };
        // A just-opened SSH pane may not yet have seen its first tick.
        pane.set_workspace_generation(self.workspace_generation);
        match pane.prepare_import(source, destination) {
            Err(err) => self.notify(err),
            Ok(request) => {
                self.start_transfer(request);
                if let Some(active) = self.transfers.active.as_mut() {
                    active.staging = Some(temp);
                }
            }
        }
    }

    pub(crate) fn start_transfer(&mut self, request: TransferRequest) {
        let remote = self.remote.workspace.is_some();
        let mut coordinator = std::mem::take(&mut self.transfers);
        coordinator.start(request, self, None);
        self.transfers = coordinator;
        if remote {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(20);
            while self.transfer_running()
                && self
                    .remote
                    .workspace
                    .as_ref()
                    .is_some_and(|workspace| !workspace.file_ops.has_running())
                && std::time::Instant::now() < deadline
            {
                self.poll_transfers();
                std::thread::yield_now();
            }
        }
    }

    pub(crate) fn cancel_transfer(&mut self, job: TransferJobRef) {
        self.transfers.cancel(job);
    }

    pub(crate) fn answer_transfer_conflict(&mut self, reply: TransferConflictReply) {
        self.transfers.answer(reply);
    }

    pub(crate) fn poll_transfers(&mut self) -> bool {
        let mut coordinator = std::mem::take(&mut self.transfers);
        let changed = coordinator.poll(self);
        self.transfers = coordinator;
        changed
    }

    pub(crate) fn transfer_running(&self) -> bool {
        self.transfers.active()
    }

    /// Global, app-owned local path reservation used by every pane and local save/move/delete
    /// admission path. Reservations last until the transfer reaches a terminal event.
    pub(crate) fn transfer_reserves_local_path(&self, path: &Path) -> bool {
        let path = normalize_local_reservation(path);
        self.transfers.active.as_ref().is_some_and(|active| {
            active
                .local_reservations
                .iter()
                .any(|held| held.overlaps(&path))
        })
    }

    #[cfg(test)]
    pub(crate) fn last_transfer_status(&self) -> Option<Arc<TransferStatus>> {
        self.transfers.last_finished.clone()
    }

    pub(crate) fn stop_active_transfer(&mut self) {
        if let Some(job) = self.transfers.active.as_ref().map(|active| active.job) {
            self.transfers.cancel(job);
        }
    }

    pub(crate) fn handle_transfer_confirm_key(&mut self, key: ratatui::crossterm::event::KeyEvent) {
        let reply = match &mut self.mode {
            crate::modes::Mode::TransferConfirm(state) => state.handle_key_at(key, self.screen),
            _ => None,
        };
        if let Some(reply) = reply {
            self.mode = crate::modes::Mode::Normal;
            self.answer_transfer_conflict(reply);
        }
    }

    pub(crate) fn handle_transfer_confirm_mouse(
        &mut self,
        event: ratatui::crossterm::event::MouseEvent,
        screen: ratatui::layout::Rect,
    ) {
        let reply = match &mut self.mode {
            crate::modes::Mode::TransferConfirm(state) => state.handle_mouse(event, screen),
            _ => None,
        };
        if let Some(reply) = reply {
            self.mode = crate::modes::Mode::Normal;
            self.answer_transfer_conflict(reply);
        }
    }

    pub(crate) fn deliver_transfer_event(&mut self, event: TransferPaneEvent) {
        let mut requests = Vec::new();
        for (id, pane) in &mut self.panes {
            let mut ctx = Ctx::new();
            pane.handle_transfer_event(&event, &mut ctx);
            requests.push((*id, ctx.take_requests()));
        }
        for (id, batch) in requests {
            self.process_pane_requests(id, batch);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_job(
    request: TransferRequest,
    job: TransferJobRef,
    workspace_generation: u64,
    workspace_root: PathBuf,
    protected_workspace: Vec<ScopedPath>,
    protected_local: Vec<PathBuf>,
    dynamic_local_protected: Arc<RwLock<Vec<PathBuf>>>,
    publication_gate: crate::publication_gate::PublicationGate,
    private_local: Vec<PathBuf>,
    remote_tx: Option<RemoteJob>,
    cancellation: Arc<Cancellation>,
    events: Sender<WorkerEvent>,
) {
    let scanning = status(
        job,
        TransferPhase::Scanning,
        TransferCounts::default(),
        None,
        None,
        0,
    );
    let _ = events.send(WorkerEvent::Status(scanning));
    let result = if let Some(remote_tx) = remote_tx {
        run_remote_job(
            request,
            job,
            workspace_generation,
            workspace_root,
            protected_workspace,
            protected_local,
            Arc::clone(&dynamic_local_protected),
            publication_gate.clone(),
            private_local,
            remote_tx,
            &cancellation,
            &events,
        )
    } else {
        run_local_job(
            request,
            job,
            workspace_root,
            protected_workspace,
            protected_local,
            dynamic_local_protected,
            publication_gate,
            private_local,
            &cancellation,
            &events,
        )
    };
    let final_status = match result {
        Ok((progress, total_bytes)) => {
            let mut terminal = status(
                job,
                if progress.successful() {
                    TransferPhase::Completed
                } else {
                    TransferPhase::Stopping
                },
                progress.counts,
                Some(progress.summary()),
                total_bytes,
                progress.scan_unknown_remainder,
            );
            terminal.completed_bytes = progress.completed_bytes;
            terminal
        }
        Err(TransferError::BeforeWrites {
            message,
            known_files,
            unknown_remainder,
            ..
        }) => status(
            job,
            TransferPhase::Stopping,
            TransferCounts {
                total: known_files,
                not_started: known_files,
                ..TransferCounts::default()
            },
            Some(message),
            None,
            unknown_remainder,
        ),
        Err(error) => before_inventory_failure_status(job, &error),
    };
    let _ = events.send(WorkerEvent::Finished(final_status));
}

#[allow(clippy::too_many_arguments)]
fn run_local_job(
    request: TransferRequest,
    job: TransferJobRef,
    workspace_root: PathBuf,
    protected_workspace: Vec<ScopedPath>,
    protected_local: Vec<PathBuf>,
    dynamic_local_protected: Arc<RwLock<Vec<PathBuf>>>,
    publication_gate: crate::publication_gate::PublicationGate,
    private_local: Vec<PathBuf>,
    cancellation: &Arc<Cancellation>,
    events: &Sender<WorkerEvent>,
) -> Result<(TransferProgress, Option<u64>), TransferError> {
    match request.operation {
        TransferOperation::RemoteCopy { .. } => Err(TransferError::ConnectionLost),
        TransferOperation::Upload {
            sources,
            destination,
        } => {
            let (source_root, roots) = local_roots(&sources)?;
            let source = LocalEndpoint::open(&source_root)?;
            let inventory = build_inventory(&source, roots, InventoryLimits::default(), &|| {
                cancellation.requested()
            })?;
            ensure_complete(&inventory)?;
            let mut destination_endpoint = LocalEndpoint::open(&workspace_root)
                .map_err(|error| known_before_write(error, &inventory))?;
            destination_endpoint.protect(protected_workspace);
            destination_endpoint.protect_dynamic(Arc::clone(&dynamic_local_protected));
            destination_endpoint.set_publication_gate(publication_gate.clone());
            destination_endpoint.set_cancellation(Arc::clone(cancellation));
            let target = scoped_rel(&destination, destination_endpoint.platform())
                .map_err(|error| known_before_write(error, &inventory))?;
            let mode = DestinationMode::Container(target);
            validate_local_admission(
                &source,
                &inventory.roots,
                &destination_endpoint,
                &mode,
                &private_local,
            )
            .map_err(|error| known_before_write(error, &inventory))?;
            let plan = plan_destinations(
                &inventory.roots,
                &inventory.entries,
                mode,
                destination_endpoint.platform(),
                ScopedPath::DEFAULT_MAX_BYTES,
            )
            .map_err(|error| known_before_write(error, &inventory))?;
            ensure_collision_free(&plan).map_err(|error| known_before_write(error, &inventory))?;
            let mut decisions = AppDecisions::new(
                job,
                inventory.regular_files,
                &inventory,
                events.clone(),
                cancellation,
            );
            let progress = run_transfer(
                &source,
                &destination_endpoint,
                &inventory,
                &plan,
                &mut decisions,
                cancellation,
                RunnerConfig {
                    job,
                    collision_policy: request.collision_policy,
                    file_limit: FILE_LIMIT,
                },
            )?;
            Ok((progress, Some(inventory.regular_file_bytes)))
        }
        TransferOperation::Download {
            sources,
            destination,
            intent,
        } => {
            let source = LocalEndpoint::open(&workspace_root)?;
            let roots = workspace_roots(&sources, source.platform())?;
            let inventory = build_inventory(&source, roots, InventoryLimits::default(), &|| {
                cancellation.requested()
            })?;
            ensure_complete(&inventory)?;
            let (mut destination_endpoint, mode) =
                local_destination(&destination, &inventory, intent, &private_local)
                    .map_err(|error| known_before_write(error, &inventory))?;
            destination_endpoint.protect(
                local_protected_paths(&destination_endpoint, &protected_local)
                    .map_err(|error| known_before_write(error, &inventory))?,
            );
            destination_endpoint.protect_dynamic(Arc::clone(&dynamic_local_protected));
            destination_endpoint.set_publication_gate(publication_gate.clone());
            destination_endpoint.set_cancellation(Arc::clone(cancellation));
            validate_local_admission(
                &source,
                &inventory.roots,
                &destination_endpoint,
                &mode,
                &private_local,
            )
            .map_err(|error| known_before_write(error, &inventory))?;
            ensure_destination_base(&destination_endpoint, &mode)
                .map_err(|error| known_before_write(error, &inventory))?;
            let plan = plan_destinations(
                &inventory.roots,
                &inventory.entries,
                mode,
                destination_endpoint.platform(),
                ScopedPath::DEFAULT_MAX_BYTES,
            )
            .map_err(|error| known_before_write(error, &inventory))?;
            ensure_collision_free(&plan).map_err(|error| known_before_write(error, &inventory))?;
            let mut decisions = AppDecisions::new(
                job,
                inventory.regular_files,
                &inventory,
                events.clone(),
                cancellation,
            );
            let progress = run_transfer(
                &source,
                &destination_endpoint,
                &inventory,
                &plan,
                &mut decisions,
                cancellation,
                RunnerConfig {
                    job,
                    collision_policy: request.collision_policy,
                    file_limit: FILE_LIMIT,
                },
            )?;
            Ok((progress, Some(inventory.regular_file_bytes)))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_remote_job(
    request: TransferRequest,
    job: TransferJobRef,
    workspace_generation: u64,
    workspace_root: PathBuf,
    protected_workspace: Vec<ScopedPath>,
    protected_local: Vec<PathBuf>,
    dynamic_local_protected: Arc<RwLock<Vec<PathBuf>>>,
    publication_gate: crate::publication_gate::PublicationGate,
    private_local: Vec<PathBuf>,
    route: RemoteJob,
    cancellation: &Arc<Cancellation>,
    events: &Sender<WorkerEvent>,
) -> Result<(TransferProgress, Option<u64>), TransferError> {
    let remote = RemoteEndpoint::connect(
        RemoteAccess::Owner(route.calls),
        workspace_generation,
        job,
        route.relay.as_ref().map(|r| r.target.clone()),
    )?;
    let publish = |source: &dyn TransferEndpoint,
                   inventory: super::inventory::InventoryReport,
                   destination: RelPath| {
        ensure_complete(&inventory)?;
        let target = scoped_rel(&destination, remote.platform)
            .map_err(|error| known_before_write(error, &inventory))?;
        let plan = plan_destinations(
            &inventory.roots,
            &inventory.entries,
            DestinationMode::Container(target),
            remote.platform,
            ScopedPath::DEFAULT_MAX_BYTES,
        )
        .map_err(|error| known_before_write(error, &inventory))?;
        ensure_collision_free(&plan).map_err(|error| known_before_write(error, &inventory))?;
        let mut decisions = AppDecisions::new(
            job,
            inventory.regular_files,
            &inventory,
            events.clone(),
            cancellation,
        );
        let mut destination = remote.destination();
        destination.protected = protected_workspace;
        let progress = run_transfer(
            source,
            &destination,
            &inventory,
            &plan,
            &mut decisions,
            cancellation,
            RunnerConfig {
                job,
                collision_policy: request.collision_policy,
                file_limit: FILE_LIMIT,
            },
        )?;
        Ok((progress, Some(inventory.regular_file_bytes)))
    };
    match request.operation {
        TransferOperation::Upload {
            sources,
            destination,
        } => {
            let (source_root, roots) = local_roots(&sources)?;
            let source = LocalEndpoint::open(&source_root)?;
            let inventory = build_inventory(&source, roots, InventoryLimits::default(), &|| {
                cancellation.requested()
            })?;
            publish(&source, inventory, destination)
        }
        TransferOperation::RemoteCopy {
            sources,
            destination,
        } => {
            let route = route.relay.ok_or(TransferError::ConnectionLost)?;
            let reader = route.source.open(cancellation)?;
            let source = RemoteEndpoint::connect(
                RemoteAccess::Read(Arc::new(reader)),
                workspace_generation,
                job,
                Some(route.source.host),
            )?;
            let roots = workspace_roots(&sources, source.platform)?;
            let inventory = build_inventory(&source, roots, InventoryLimits::default(), &|| {
                cancellation.requested()
            })?;
            publish(&source, inventory, destination)
        }
        TransferOperation::Download {
            sources,
            destination,
            intent,
        } => {
            let roots = workspace_roots(&sources, remote.platform)?;
            let inventory = build_inventory(&remote, roots, InventoryLimits::default(), &|| {
                cancellation.requested()
            })?;
            ensure_complete(&inventory)?;
            let (mut destination_endpoint, mode) =
                local_destination(&destination, &inventory, intent, &private_local)
                    .map_err(|error| known_before_write(error, &inventory))?;
            destination_endpoint.protect(
                local_protected_paths(&destination_endpoint, &protected_local)
                    .map_err(|error| known_before_write(error, &inventory))?,
            );
            destination_endpoint.protect_dynamic(dynamic_local_protected);
            destination_endpoint.set_publication_gate(publication_gate);
            destination_endpoint.set_cancellation(Arc::clone(cancellation));
            ensure_destination_base(&destination_endpoint, &mode)
                .map_err(|error| known_before_write(error, &inventory))?;
            let plan = plan_destinations(
                &inventory.roots,
                &inventory.entries,
                mode,
                destination_endpoint.platform(),
                ScopedPath::DEFAULT_MAX_BYTES,
            )
            .map_err(|error| known_before_write(error, &inventory))?;
            ensure_collision_free(&plan).map_err(|error| known_before_write(error, &inventory))?;
            let mut decisions = AppDecisions::new(
                job,
                inventory.regular_files,
                &inventory,
                events.clone(),
                cancellation,
            );
            let progress = run_transfer(
                &remote,
                &destination_endpoint,
                &inventory,
                &plan,
                &mut decisions,
                cancellation,
                RunnerConfig {
                    job,
                    collision_policy: request.collision_policy,
                    file_limit: FILE_LIMIT,
                },
            )?;
            let _ = workspace_root;
            Ok((progress, Some(inventory.regular_file_bytes)))
        }
    }
}

fn ensure_collision_free(plan: &super::destination::DestinationPlan) -> Result<(), TransferError> {
    if plan.collisions.is_empty() {
        Ok(())
    } else {
        Err(TransferError::UnsafePath(
            "multiple selected entries map to the same exact destination name".into(),
        ))
    }
}

fn ensure_complete(report: &super::inventory::InventoryReport) -> Result<(), TransferError> {
    if report.complete() {
        Ok(())
    } else {
        Err(known_before_write(
            TransferError::Io("transfer scan was cancelled or incomplete".into()),
            report,
        ))
    }
}

fn known_before_write(
    error: TransferError,
    report: &super::inventory::InventoryReport,
) -> TransferError {
    let scan_errors: Vec<String> = report
        .errors
        .iter()
        .map(|issue| format!("{}: {}", issue.path, issue.message))
        .collect();
    let mut progress = TransferProgress::new(report.regular_files, report.complete());
    progress.finish_unstarted();
    progress.skipped_git = report.skipped_git;
    progress.skipped_links = report.skipped_links;
    progress.skipped_special = report.skipped_special;
    progress.scan_unknown_remainder = report.unknown_remainder;
    progress.errors.push(error.to_string());
    progress.errors.extend(scan_errors.iter().cloned());
    TransferError::BeforeWrites {
        message: progress.summary(),
        known_files: report.regular_files,
        unknown_remainder: report.unknown_remainder,
        skipped_git: report.skipped_git,
        skipped_links: report.skipped_links,
        skipped_special: report.skipped_special,
        scan_errors,
    }
}

struct AppDecisions<'a> {
    job: TransferJobRef,
    total: u64,
    total_bytes: u64,
    events: Sender<WorkerEvent>,
    cancellation: &'a Arc<Cancellation>,
    counts: TransferCounts,
    completed_bytes: u64,
    current: Option<TransferPath>,
    current_size: Option<u64>,
}

impl<'a> AppDecisions<'a> {
    fn new(
        job: TransferJobRef,
        total: u64,
        inventory: &super::inventory::InventoryReport,
        events: Sender<WorkerEvent>,
        cancellation: &'a Arc<Cancellation>,
    ) -> Self {
        Self {
            job,
            total,
            total_bytes: inventory.regular_file_bytes,
            events,
            cancellation,
            counts: TransferCounts {
                total,
                ..TransferCounts::default()
            },
            completed_bytes: 0,
            current: None,
            current_size: None,
        }
    }
}

impl super::conflict::ConflictDecisionChannel for AppDecisions<'_> {
    fn decide(&mut self, conflict: &TransferConflict) -> Option<TransferConflictReply> {
        if self.cancellation.requested() {
            return None;
        }
        let ordinal = self
            .counts
            .copied
            .saturating_add(self.counts.skipped)
            .saturating_add(self.counts.failed)
            .saturating_add(self.counts.outcome_unknown)
            .saturating_add(1);
        let (tx, rx) = mpsc::channel();
        let direction = match (&conflict.source, &conflict.target) {
            (TransferPath::Local(_), TransferPath::Workspace(_)) => {
                robotou_core::t!("Upload to workspace")
            }
            (TransferPath::Workspace(_), TransferPath::Local(_)) => {
                robotou_core::t!("Download to this machine")
            }
            _ => robotou_core::t!("File transfer"),
        };
        let mut waiting = status(
            self.job,
            TransferPhase::AwaitingConflict,
            self.counts,
            Some(robotou_core::t!("waiting for conflict decision")),
            Some(self.total_bytes),
            0,
        );
        waiting.current = self.current.clone();
        waiting.completed_bytes = self.completed_bytes;
        let _ = self.events.send(WorkerEvent::Status(waiting));
        let _ = self.events.send(WorkerEvent::Conflict {
            conflict: Arc::new(conflict.clone()),
            details: TransferConflictDetails {
                direction,
                source_size: self.current_size,
                current_file: ordinal,
                total_files: self.total,
                copied: self.counts.copied,
                skipped: self.counts.skipped,
                overwrite_disabled_reason: (!conflict.overwrite_allowed)
                    .then(|| robotou_core::t!("Overwrite is unavailable for this destination.")),
            },
            reply: tx,
        });
        let reply = rx.recv().ok().filter(|reply| reply.job == self.job);
        let mut resumed = status(
            self.job,
            if self.cancellation.requested() {
                TransferPhase::Stopping
            } else {
                TransferPhase::Copying
            },
            self.counts,
            None,
            Some(self.total_bytes),
            0,
        );
        resumed.current = self.current.clone();
        resumed.completed_bytes = self.completed_bytes;
        let _ = self.events.send(WorkerEvent::Status(resumed));
        reply
    }

    fn progress(
        &mut self,
        current: Option<TransferPath>,
        current_size: Option<u64>,
        counts: TransferCounts,
        completed_bytes: u64,
    ) {
        self.current = current.clone();
        self.current_size = current_size;
        self.counts = counts;
        self.completed_bytes = completed_bytes;
        let mut update = status(
            self.job,
            if self.cancellation.requested() {
                TransferPhase::Stopping
            } else {
                TransferPhase::Copying
            },
            counts,
            None,
            Some(self.total_bytes),
            0,
        );
        update.current = current;
        update.completed_bytes = completed_bytes;
        let _ = self.events.send(WorkerEvent::Status(update));
    }
}

#[derive(Clone)]
enum RemoteAccess {
    Owner(Sender<RemoteCall>),
    Read(Arc<crate::remote_file_ops::RelayReader>),
}

struct RemoteEndpoint {
    calls: RemoteAccess,
    host: Option<relay::Host>,
    workspace_generation: u64,
    job: TransferJobRef,
    next: AtomicU64,
    platform: EndpointPlatform,
    destination: bool,
    protected: Vec<ScopedPath>,
}

impl RemoteEndpoint {
    fn connect(
        calls: RemoteAccess,
        workspace_generation: u64,
        job: TransferJobRef,
        host: Option<relay::Host>,
    ) -> Result<Self, TransferError> {
        let endpoint = Self {
            calls,
            host,
            workspace_generation,
            job,
            next: AtomicU64::new(1),
            platform: EndpointPlatform::Unix,
            destination: false,
            protected: Vec::new(),
        };
        let capabilities = match endpoint.call(RemoteTransferRequest::Capabilities)? {
            RemoteTransferResult::Capabilities(result) => result.map_err(remote_error)?,
            _ => return Err(TransferError::Io("wrong host capability answer".into())),
        };
        if !capabilities.available {
            return Err(TransferError::Io(
                "this host needs an updated robotou server for folder transfers".into(),
            ));
        }
        if endpoint
            .host
            .as_ref()
            .is_some_and(|host| host.platform() != capabilities.platform)
        {
            return Err(TransferError::Io(robotou_core::t!(
                "the remote workspace changed during the transfer"
            )));
        }
        Ok(Self {
            platform: capabilities.platform,
            ..endpoint
        })
    }

    fn destination(&self) -> Self {
        Self {
            calls: self.calls.clone(),
            host: self.host.clone(),
            workspace_generation: self.workspace_generation,
            job: self.job,
            next: AtomicU64::new(self.next.load(Ordering::Relaxed)),
            platform: self.platform,
            destination: true,
            protected: self.protected.clone(),
        }
    }

    fn call(&self, request: RemoteTransferRequest) -> Result<RemoteTransferResult, TransferError> {
        self.call_interruptible(request, &|| false)?
            .ok_or(TransferError::ConnectionLost)
    }

    fn call_interruptible(
        &self,
        request: RemoteTransferRequest,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<RemoteTransferResult>, TransferError> {
        let calls = match &self.calls {
            RemoteAccess::Owner(calls) => calls,
            RemoteAccess::Read(reader) => {
                return reader.read(request).map(Some).map_err(TransferError::Io)
            }
        };
        let entry = self.next.fetch_add(1, Ordering::Relaxed);
        let operation = RemoteTransferRef {
            workspace_generation: self.workspace_generation,
            job: self.job,
            entry,
            entry_generation: 1,
        };
        let (tx, rx) = mpsc::channel();
        calls
            .send(RemoteCall {
                operation,
                request,
                reply: tx,
            })
            .map_err(|_| TransferError::ConnectionLost)?;
        loop {
            if cancelled() {
                return Ok(None);
            }
            match rx.recv_timeout(std::time::Duration::from_millis(10)) {
                Ok(result) => return result.map(Some).map_err(TransferError::Io),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(TransferError::ConnectionLost)
                }
            }
        }
    }

    fn metadata_snapshot(metadata: ScopedMetadata) -> EntrySnapshot {
        EntrySnapshot {
            kind: match metadata.kind {
                ScopedEntryKind::File => EntryType::RegularFile,
                ScopedEntryKind::Directory => EntryType::Directory,
                ScopedEntryKind::Link => EntryType::Link,
                ScopedEntryKind::Other => EntryType::Special,
            },
            len: metadata.size,
            version: (metadata.kind == ScopedEntryKind::File).then(|| TransferTargetVersion {
                size: metadata.size,
                modified_ns: metadata
                    .mtime
                    .map(|seconds| i128::from(seconds) * 1_000_000_000),
                content_hash: None,
            }),
        }
    }
}

impl InventorySource for RemoteEndpoint {
    fn platform(&self) -> EndpointPlatform {
        self.platform
    }

    fn stat(&self, path: &ScopedPath) -> Result<EntrySnapshot, TransferError> {
        match self.call(RemoteTransferRequest::Stat { path: path.clone() })? {
            RemoteTransferResult::Stat(result) => result
                .map_err(remote_error)?
                .map(Self::metadata_snapshot)
                .ok_or(TransferError::NotFound),
            _ => Err(TransferError::Io("wrong host stat answer".into())),
        }
    }

    fn list(
        &self,
        directory: &ScopedPath,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<InventoryListing, TransferError> {
        if cancelled() {
            return Ok(InventoryListing {
                cancelled: true,
                ..InventoryListing::default()
            });
        }
        let listing = match self.call_interruptible(
            RemoteTransferRequest::List {
                dir: directory.clone(),
                cap: LIST_LIMIT,
            },
            cancelled,
        )? {
            None => {
                return Ok(InventoryListing {
                    cancelled: true,
                    ..InventoryListing::default()
                })
            }
            Some(RemoteTransferResult::List(result)) => result.map_err(remote_error)?,
            Some(_) => return Err(TransferError::Io("wrong host list answer".into())),
        };
        let mut entries = Vec::new();
        let mut issues = Vec::new();
        for item in listing.items {
            if cancelled() {
                return Ok(InventoryListing {
                    entries,
                    issues,
                    complete: false,
                    cancelled: true,
                });
            }
            match item {
                ScopedListItem::Entry { name, metadata } => {
                    entries.push((name, Self::metadata_snapshot(metadata)));
                }
                ScopedListItem::Issue {
                    name: Some(name),
                    kind: ScopedIssueKind::Excluded,
                    ..
                } if name.eq_ignore_ascii_case(".git") => {
                    entries.push((
                        name,
                        EntrySnapshot {
                            kind: EntryType::Directory,
                            len: 0,
                            version: None,
                        },
                    ));
                }
                ScopedListItem::Issue { name, message, .. } => {
                    issues.push(ListIssue { name, message });
                }
            }
        }
        Ok(InventoryListing {
            entries,
            issues,
            complete: listing.complete,
            cancelled: false,
        })
    }
}

impl TransferEndpoint for RemoteEndpoint {
    fn stat(&self, path: &ScopedPath) -> Result<Option<ExistingEntry>, TransferError> {
        let metadata = match self.call(RemoteTransferRequest::Stat { path: path.clone() })? {
            RemoteTransferResult::Stat(result) => result.map_err(remote_error)?,
            _ => return Err(TransferError::Io("wrong host stat answer".into())),
        };
        let Some(metadata) = metadata else {
            return Ok(None);
        };
        let actual_name = metadata.actual_name.clone();
        let mut snapshot = Self::metadata_snapshot(metadata);
        if self.destination && snapshot.kind == EntryType::RegularFile {
            let fetched = self.fetch(path, FILE_LIMIT)?;
            snapshot.version = Some(fetched.version.transfer_target());
            snapshot.len = fetched.version.size;
        }
        let mut names: Vec<String> = path.components().map(str::to_owned).collect();
        if let (Some(leaf), Some(actual_name)) = (names.last_mut(), actual_name) {
            *leaf = actual_name;
        }
        let actual = ScopedPath::from_names(names, self.platform, ScopedPath::DEFAULT_MAX_BYTES)
            .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
        Ok(Some(ExistingEntry {
            path: actual,
            snapshot,
        }))
    }

    fn read_stable(
        &self,
        path: &ScopedPath,
        expected: &EntrySnapshot,
        limit: u64,
    ) -> Result<Vec<u8>, TransferError> {
        let fetched = self.fetch(path, limit)?;
        let version = fetched.version.transfer_target();
        if version.size != expected.len
            || expected
                .version
                .and_then(|expected| expected.modified_ns)
                .is_some_and(|mtime| version.modified_ns != Some(mtime))
        {
            return Err(TransferError::SourceChanged(path.to_string()));
        }
        Ok(fetched.data)
    }

    fn create_dir(&self, path: &ScopedPath) -> Result<CreateDirResult, TransferError> {
        match self.call(RemoteTransferRequest::Mkdir { path: path.clone() })? {
            RemoteTransferResult::Mkdir(result) => match result {
                Ok(result) if result.created => Ok(CreateDirResult::Created),
                other => TransferEndpoint::stat(self, path)?
                    .map(CreateDirResult::Conflict)
                    .ok_or_else(|| match other {
                        Err(error) => remote_error(error),
                        Ok(_) => TransferError::DestinationChanged,
                    }),
            },
            _ => Err(TransferError::Io("wrong host mkdir answer".into())),
        }
    }

    fn commit_file(
        &self,
        path: &ScopedPath,
        bytes: &[u8],
        expected: Option<TransferTargetVersion>,
        limit: u64,
    ) -> Result<CommitResult, TransferError> {
        let creating = expected.is_none();
        match self.call(RemoteTransferRequest::Write {
            path: path.clone(),
            data: bytes.to_vec(),
            observed: expected,
            limit,
        })? {
            RemoteTransferResult::Write(result) => match result.map_err(remote_error) {
                Ok(_) => Ok(CommitResult::Committed),
                Err(TransferError::DestinationChanged) if creating => {
                    TransferEndpoint::stat(self, path)?
                        .map(CommitResult::Conflict)
                        .ok_or(TransferError::DestinationChanged)
                }
                Err(TransferError::DestinationChanged) => Err(TransferError::DestinationChanged),
                Err(error) => Err(error),
            },
            _ => Err(TransferError::Io("wrong host write answer".into())),
        }
    }

    fn overwrite_allowed(&self, path: &ScopedPath) -> bool {
        !self.protected.iter().any(|protected| {
            protected.collision_key(self.platform) == path.collision_key(self.platform)
        })
    }

    fn display_path(&self, path: &ScopedPath) -> TransferPath {
        let relative = path.components().collect::<Vec<_>>().join("/");
        if let Some(host) = &self.host {
            return TransferPath::Remote(host.label(&relative));
        }
        TransferPath::Workspace(RelPath::parse(&relative).unwrap_or_else(|_| RelPath::root()))
    }
}

impl RemoteEndpoint {
    fn fetch(&self, path: &ScopedPath, limit: u64) -> Result<Fetched, TransferError> {
        match self.call(RemoteTransferRequest::Read {
            path: path.clone(),
            limit,
        })? {
            RemoteTransferResult::Read(result) => result.map_err(remote_error),
            _ => Err(TransferError::Io("wrong host read answer".into())),
        }
    }
}

fn remote_error(error: ScopedError) -> TransferError {
    match error {
        ScopedError::Conflict(_) => TransferError::DestinationChanged,
        ScopedError::NotFound(_) => TransferError::NotFound,
        ScopedError::ConnectionLost(_) => TransferError::ConnectionLost,
        ScopedError::UnknownCommit(_) => TransferError::UnknownWriteResult,
        ScopedError::PermissionDenied(message) | ScopedError::HostTooOld(message) => {
            TransferError::Io(message)
        }
        ScopedError::Io(error) => TransferError::Io(error.to_string()),
    }
}

fn protected_workspace_paths(app: &App) -> Result<Vec<ScopedPath>, TransferError> {
    let root = app.files_root();
    let platform = app
        .remote
        .workspace
        .as_ref()
        .map_or_else(local_platform, |workspace| {
            if workspace.windows {
                EndpointPlatform::Windows
            } else {
                EndpointPlatform::Unix
            }
        });
    let mut protected = Vec::new();
    for path in app.unsaved_paths() {
        // Remote editor buffers can use the resolved or verbatim cache name.
        if let Some(rel) = app
            .remote
            .workspace
            .as_ref()
            .and_then(|ws| ws.copies.rel(&path))
        {
            protected.push(scoped_rel(&rel, platform)?);
        } else if let Ok(relative) = path.strip_prefix(&root) {
            protected.push(
                ScopedPath::parse(relative, platform)
                    .map_err(|error| TransferError::UnsafePath(error.to_string()))?,
            );
        }
    }
    if let Some(workspace) = &app.remote.workspace {
        for (path, entry) in &workspace.copies.entries {
            if entry.state != crate::remote_files::CopyState::OnHost {
                let rel = RelPath::parse(path)
                    .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
                protected.push(scoped_rel(&rel, platform)?);
            }
        }
    }
    Ok(protected)
}

fn local_private_roots(app: &App) -> Vec<PathBuf> {
    let mut private = Vec::new();
    if let Some(data) = robotou_core::config::data_dir() {
        private.push(normalize_local_reservation(&data));
    }
    if let Some(cache) = app.remote.cache_base() {
        private.push(normalize_local_reservation(&cache));
    }
    private
}

fn local_destination_is_private(app: &App, destination: &Path) -> bool {
    let destination = normalize_local_reservation(destination);
    local_private_roots(app)
        .into_iter()
        .any(|root| local_path_starts_with(&destination, &root))
}

fn local_paths_equal(left: &Path, right: &Path) -> bool {
    local_path_starts_with(left, right) && local_path_starts_with(right, left)
}

#[cfg(not(windows))]
fn local_path_starts_with(path: &Path, base: &Path) -> bool {
    path.starts_with(base)
}

#[cfg(windows)]
fn local_path_starts_with(path: &Path, base: &Path) -> bool {
    let mut path = path.components();
    base.components().all(|base_component| {
        path.next()
            .is_some_and(|path_component| windows_component_eq(path_component, base_component))
    })
}

#[cfg(windows)]
fn windows_component_eq(left: Component<'_>, right: Component<'_>) -> bool {
    match (left, right) {
        (Component::Prefix(left), Component::Prefix(right)) => windows_prefix_eq(left, right),
        _ => left
            .as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy()),
    }
}

#[cfg(windows)]
fn windows_prefix_eq(left: PrefixComponent<'_>, right: PrefixComponent<'_>) -> bool {
    let names_equal = |left: &std::ffi::OsStr, right: &std::ffi::OsStr| {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    };
    match (left.kind(), right.kind()) {
        (Prefix::Disk(left), Prefix::Disk(right))
        | (Prefix::Disk(left), Prefix::VerbatimDisk(right))
        | (Prefix::VerbatimDisk(left), Prefix::Disk(right))
        | (Prefix::VerbatimDisk(left), Prefix::VerbatimDisk(right)) => {
            left.eq_ignore_ascii_case(&right)
        }
        (Prefix::UNC(left_server, left_share), Prefix::UNC(right_server, right_share))
        | (Prefix::UNC(left_server, left_share), Prefix::VerbatimUNC(right_server, right_share))
        | (Prefix::VerbatimUNC(left_server, left_share), Prefix::UNC(right_server, right_share))
        | (
            Prefix::VerbatimUNC(left_server, left_share),
            Prefix::VerbatimUNC(right_server, right_share),
        ) => names_equal(left_server, right_server) && names_equal(left_share, right_share),
        (Prefix::DeviceNS(left), Prefix::DeviceNS(right))
        | (Prefix::Verbatim(left), Prefix::Verbatim(right)) => names_equal(left, right),
        _ => false,
    }
}

fn normalize_local_reservation(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut existing = absolute.as_path();
    let mut suffix = Vec::new();
    loop {
        if let Ok(resolved) = std::fs::canonicalize(existing) {
            let mut result = resolved;
            for component in suffix.iter().rev() {
                result.push(component);
            }
            return result;
        }
        let Some(name) = existing.file_name() else {
            return absolute;
        };
        suffix.push(name.to_owned());
        let Some(parent) = existing.parent() else {
            return absolute;
        };
        existing = parent;
    }
}

fn request_local_reservations(
    request: &TransferRequest,
    workspace_root: &Path,
    workspace_is_local: bool,
) -> Vec<LocalReservation> {
    let mut reservations = Vec::new();
    match &request.operation {
        TransferOperation::RemoteCopy { .. } => {}
        TransferOperation::Upload {
            sources,
            destination,
        } => {
            reservations.extend(sources.iter().map(|path| LocalReservation {
                path: normalize_local_reservation(path),
                subtree: true,
            }));
            if workspace_is_local {
                let container = destination.to_local(workspace_root);
                reservations.extend(sources.iter().filter_map(|source| {
                    source.file_name().map(|name| LocalReservation {
                        path: normalize_local_reservation(&container.join(name)),
                        subtree: true,
                    })
                }));
            }
        }
        TransferOperation::Download {
            sources,
            destination,
            ..
        } => {
            reservations.push(LocalReservation {
                path: normalize_local_reservation(destination),
                subtree: true,
            });
            if workspace_is_local {
                reservations.extend(sources.iter().map(|source| LocalReservation {
                    path: normalize_local_reservation(&source.to_local(workspace_root)),
                    subtree: true,
                }));
            }
        }
    }
    reservations
}

fn local_protected_paths(
    endpoint: &LocalEndpoint,
    paths: &[PathBuf],
) -> Result<Vec<ScopedPath>, TransferError> {
    paths
        .iter()
        .filter_map(|path| {
            normalize_local_reservation(path)
                .strip_prefix(endpoint.root())
                .ok()
                .map(Path::to_path_buf)
        })
        .map(|relative| {
            ScopedPath::parse(&relative, endpoint.platform())
                .map_err(|error| TransferError::UnsafePath(error.to_string()))
        })
        .collect()
}

fn local_roots(sources: &[PathBuf]) -> Result<(PathBuf, Vec<RootSpec>), TransferError> {
    if sources.is_empty() {
        return Err(TransferError::UnsafePath("no transfer source".into()));
    }
    let typed: Vec<PathBuf> = sources
        .iter()
        .map(|path| {
            if path.is_absolute() {
                Ok(path.clone())
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(path))
                    .map_err(TransferError::from)
            }
        })
        .collect::<Result<_, _>>()?;
    // A source explicitly chosen by the user may itself be a link, or have linked parents.
    // Resolve that spelling exactly once. The scoped endpoint then inventories the real tree
    // without following any links found below the selected root.
    let resolved: Vec<PathBuf> = typed
        .iter()
        .map(|path| std::fs::canonicalize(path).map_err(TransferError::from))
        .collect::<Result<_, _>>()?;
    let parents: Vec<&Path> = resolved
        .iter()
        .map(|path| {
            path.parent()
                .ok_or_else(|| TransferError::UnsafePath(path.display().to_string()))
        })
        .collect::<Result<_, TransferError>>()?;
    let root = common_ancestor(&parents).ok_or_else(|| {
        TransferError::UnsafePath("sources do not share a filesystem root".into())
    })?;
    let platform = local_platform();
    let roots = resolved
        .iter()
        .zip(&typed)
        .map(|(path, typed)| {
            let relative = path
                .strip_prefix(&root)
                .map_err(|_| TransferError::UnsafePath(path.display().to_string()))?;
            let scoped = ScopedPath::parse(relative, platform)
                .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
            let basename = typed
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| TransferError::UnsafePath(typed.display().to_string()))?
                .to_owned();
            Ok(RootSpec {
                path: scoped,
                basename,
            })
        })
        .collect::<Result<_, TransferError>>()?;
    Ok((root, roots))
}

fn resolve_local_directory(path: &Path) -> Result<(LocalEndpoint, ScopedPath), TransferError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut ancestor = absolute.clone();
    let resolved_ancestor = loop {
        match std::fs::canonicalize(&ancestor) {
            Ok(resolved) => break resolved,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !ancestor.pop() {
                    return Err(error.into());
                }
            }
            Err(error) => return Err(error.into()),
        }
    };
    let suffix = absolute
        .strip_prefix(&ancestor)
        .map_err(|_| TransferError::UnsafePath(path.display().to_string()))?;
    let endpoint = LocalEndpoint::open(&resolved_ancestor)?;
    let relative = ScopedPath::parse(suffix, endpoint.platform())
        .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
    Ok((endpoint, relative))
}

fn common_ancestor(paths: &[&Path]) -> Option<PathBuf> {
    let first = paths.first()?;
    let mut components: Vec<Component<'_>> = first.components().collect();
    for path in &paths[1..] {
        let other: Vec<Component<'_>> = path.components().collect();
        let shared = components
            .iter()
            .zip(other.iter())
            .take_while(|(left, right)| left == right)
            .count();
        components.truncate(shared);
    }
    let mut root = PathBuf::new();
    for component in components {
        root.push(component.as_os_str());
    }
    (!root.as_os_str().is_empty()).then_some(root)
}

fn workspace_roots(
    sources: &[RelPath],
    platform: EndpointPlatform,
) -> Result<Vec<RootSpec>, TransferError> {
    sources
        .iter()
        .map(|source| {
            let path = scoped_rel(source, platform)?;
            let basename = source
                .as_str()
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    TransferError::UnsafePath("workspace root is not transferable".into())
                })?
                .to_owned();
            Ok(RootSpec { path, basename })
        })
        .collect()
}

fn scoped_rel(path: &RelPath, platform: EndpointPlatform) -> Result<ScopedPath, TransferError> {
    ScopedPath::from_names(
        path.as_str().split('/').filter(|name| !name.is_empty()),
        platform,
        ScopedPath::DEFAULT_MAX_BYTES,
    )
    .map_err(|error| TransferError::UnsafePath(error.to_string()))
}

fn local_destination(
    destination: &Path,
    inventory: &super::inventory::InventoryReport,
    intent: TransferDestinationIntent,
    private_roots: &[PathBuf],
) -> Result<(LocalEndpoint, DestinationMode), TransferError> {
    let single_file = inventory.roots.len() == 1
        && inventory.entries.len() == 1
        && inventory.entries[0].snapshot.kind == EntryType::RegularFile;
    let (endpoint, mode) = if intent == TransferDestinationIntent::ExactFile && single_file {
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let (endpoint, parent_path) = resolve_local_directory(parent)?;
        let name = destination
            .file_name()
            .ok_or_else(|| TransferError::UnsafePath(destination.display().to_string()))?;
        let target = parent_path
            .join_name(name, endpoint.platform(), ScopedPath::DEFAULT_MAX_BYTES)
            .map_err(|error| TransferError::UnsafePath(error.to_string()))?;
        (endpoint, DestinationMode::SingleFileTarget(target))
    } else {
        let (endpoint, container) = resolve_local_directory(destination)?;
        (endpoint, DestinationMode::Container(container))
    };
    let mapped_roots: Vec<PathBuf> = match &mode {
        DestinationMode::SingleFileTarget(path) => {
            vec![endpoint.root().join(path.to_path_buf())]
        }
        DestinationMode::Container(container) => inventory
            .roots
            .iter()
            .map(|root| {
                endpoint
                    .root()
                    .join(container.to_path_buf())
                    .join(&root.basename)
            })
            .collect(),
    };
    if mapped_roots.iter().any(|mapped| {
        private_roots
            .iter()
            .any(|private| mapped.starts_with(private) || private.starts_with(mapped))
    }) {
        return Err(TransferError::UnsafePath(
            "destination overlaps robotou private data/cache".into(),
        ));
    }
    Ok((endpoint, mode))
}

fn ensure_destination_base(
    endpoint: &LocalEndpoint,
    mode: &DestinationMode,
) -> Result<(), TransferError> {
    let base = match mode {
        DestinationMode::Container(container) => container.clone(),
        DestinationMode::SingleFileTarget(target) => ScopedPath::from_names(
            target
                .components()
                .take(target.components().len().saturating_sub(1)),
            endpoint.platform(),
            ScopedPath::DEFAULT_MAX_BYTES,
        )
        .map_err(|error| TransferError::UnsafePath(error.to_string()))?,
    };
    if !base.is_root() {
        match endpoint.create_dir(&base)? {
            CreateDirResult::Created | CreateDirResult::ExistingExact => {}
            CreateDirResult::Conflict(existing)
                if existing.snapshot.kind == EntryType::Directory => {}
            CreateDirResult::Conflict(_) => return Err(TransferError::DestinationChanged),
        }
    }
    Ok(())
}

fn validate_local_admission(
    source: &LocalEndpoint,
    roots: &[RootSpec],
    destination: &LocalEndpoint,
    mode: &DestinationMode,
    private_roots: &[PathBuf],
) -> Result<(), TransferError> {
    let source_paths: Vec<_> = roots
        .iter()
        .map(|root| normalize_local_reservation(&source.root().join(root.path.to_path_buf())))
        .collect();
    let destination_paths: Vec<_> = roots
        .iter()
        .map(|root| {
            normalize_local_reservation(&match mode {
                DestinationMode::SingleFileTarget(path) => {
                    destination.root().join(path.to_path_buf())
                }
                DestinationMode::Container(container) => destination
                    .root()
                    .join(container.to_path_buf())
                    .join(&root.basename),
            })
        })
        .collect();
    if source_paths.iter().any(|source_path| {
        destination_paths.iter().any(|destination_path| {
            local_path_starts_with(source_path, destination_path)
                || local_path_starts_with(destination_path, source_path)
        })
    }) {
        return Err(TransferError::UnsafePath(
            "source and destination overlap".into(),
        ));
    }
    if destination_paths.iter().any(|destination_path| {
        private_roots.iter().any(|private| {
            local_path_starts_with(destination_path, private)
                || local_path_starts_with(private, destination_path)
        })
    }) {
        return Err(TransferError::UnsafePath(
            "destination overlaps robotou private data/cache".into(),
        ));
    }
    Ok(())
}

fn local_platform() -> EndpointPlatform {
    if cfg!(windows) {
        EndpointPlatform::Windows
    } else {
        EndpointPlatform::Unix
    }
}

fn display_transfer_path(path: &TransferPath) -> String {
    match path {
        TransferPath::Local(path) => path.display().to_string(),
        TransferPath::Workspace(path) => path.as_str().to_owned(),
        TransferPath::Remote(path) => path.clone(),
    }
}

fn before_inventory_failure_status(job: TransferJobRef, error: &TransferError) -> TransferStatus {
    status(
        job,
        TransferPhase::Stopping,
        TransferCounts::default(),
        Some(robotou_core::t!(
            "transfer stopped before inventory: 0 copied, 0 skipped, 0 failed, 0 not started; unscanned scope is unknown; {error}",
            error = error
        )),
        None,
        1,
    )
}

fn status(
    job: TransferJobRef,
    phase: TransferPhase,
    counts: TransferCounts,
    message: Option<String>,
    total_bytes: Option<u64>,
    unscanned_roots: u64,
) -> TransferStatus {
    TransferStatus {
        job,
        phase,
        current: None,
        counts,
        completed_bytes: 0,
        total_bytes,
        unscanned_roots,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::{TransferCollisionPolicy, TransferRequestId};

    #[test]
    fn local_workspace_reservations_cover_both_sides_and_ancestors() {
        #[cfg(windows)]
        {
            assert!(local_path_starts_with(
                Path::new(r"\\?\C:\Work\Nested\file.txt"),
                Path::new(r"c:/work/nested"),
            ));
            assert!(local_paths_equal(
                Path::new(r"\\Server\Share\Folder"),
                Path::new(r"\\?\UNC\server\share\folder"),
            ));
        }
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("outside/source.txt");
        let workspace = temp.path().join("workspace");
        let upload = TransferRequest {
            id: TransferRequestId(1),
            workspace_generation: 1,
            mark_generation: None,
            collision_policy: TransferCollisionPolicy::Ask,
            operation: TransferOperation::Upload {
                sources: vec![source.clone()],
                destination: RelPath::parse("nested").unwrap(),
            },
        };
        let reservations = request_local_reservations(&upload, &workspace, true);
        assert!(reservations.iter().any(|held| held.overlaps(&source)));
        assert!(reservations
            .iter()
            .any(|held| held.overlaps(&workspace.join("nested/source.txt"))));
        assert!(reservations
            .iter()
            .any(|held| held.overlaps(&workspace.join("nested"))));

        let download = TransferRequest {
            id: TransferRequestId(2),
            workspace_generation: 1,
            mark_generation: None,
            collision_policy: TransferCollisionPolicy::Ask,
            operation: TransferOperation::Download {
                sources: vec![RelPath::parse("src/main.rs").unwrap()],
                destination: temp.path().join("download"),
                intent: TransferDestinationIntent::Container,
            },
        };
        let reservations = request_local_reservations(&download, &workspace, true);
        assert!(reservations
            .iter()
            .any(|held| held.overlaps(&workspace.join("src"))));
    }

    #[test]
    fn destination_base_accepts_an_existing_directory_but_refuses_a_file() {
        let temp = tempfile::tempdir().unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let directory = ScopedPath::from_names(
            ["directory"],
            endpoint.platform(),
            ScopedPath::DEFAULT_MAX_BYTES,
        )
        .unwrap();
        std::fs::create_dir(temp.path().join("directory")).unwrap();
        assert!(ensure_destination_base(&endpoint, &DestinationMode::Container(directory)).is_ok());

        let file =
            ScopedPath::from_names(["file"], endpoint.platform(), ScopedPath::DEFAULT_MAX_BYTES)
                .unwrap();
        std::fs::write(temp.path().join("file"), b"not a directory").unwrap();
        assert!(matches!(
            ensure_destination_base(&endpoint, &DestinationMode::Container(file)),
            Err(TransferError::DestinationChanged)
        ));
    }

    #[test]
    fn incomplete_scan_preserves_known_not_started_counts_and_unknown_remainder() {
        let report = super::super::inventory::InventoryReport {
            regular_files: 3,
            unknown_remainder: 2,
            cancelled: true,
            ..super::super::inventory::InventoryReport::default()
        };
        assert!(matches!(
            ensure_complete(&report),
            Err(TransferError::BeforeWrites {
                known_files: 3,
                unknown_remainder: 2,
                ..
            })
        ));
    }

    #[test]
    fn complete_inventory_refusals_keep_counts_exclusions_and_every_scan_error() {
        let report = super::super::inventory::InventoryReport {
            regular_files: 2,
            skipped_git: 1,
            skipped_links: 2,
            errors: vec![
                super::super::inventory::ScanError {
                    path: ScopedPath::from_names(
                        ["a"],
                        EndpointPlatform::Unix,
                        ScopedPath::DEFAULT_MAX_BYTES,
                    )
                    .unwrap(),
                    message: "first scan error".into(),
                },
                super::super::inventory::ScanError {
                    path: ScopedPath::from_names(
                        ["b"],
                        EndpointPlatform::Unix,
                        ScopedPath::DEFAULT_MAX_BYTES,
                    )
                    .unwrap(),
                    message: "second scan error".into(),
                },
            ],
            ..super::super::inventory::InventoryReport::default()
        };
        let TransferError::BeforeWrites {
            message,
            known_files,
            skipped_git,
            skipped_links,
            scan_errors,
            ..
        } = known_before_write(
            TransferError::UnsafePath("duplicate mapped destination".into()),
            &report,
        )
        else {
            panic!("expected a report-preserving refusal")
        };
        assert_eq!(known_files, 2);
        assert_eq!((skipped_git, skipped_links), (1, 2));
        assert_eq!(scan_errors.len(), 2);
        assert!(message.contains("0 copied, 0 skipped, 0 failed, 2 not started"));
        assert!(message.contains("1 .git, 2 link/junction"));
        assert!(message.contains("first scan error") && message.contains("second scan error"));
        assert!(message.contains("duplicate mapped destination"));
    }

    #[test]
    fn failure_before_inventory_reports_counts_and_unknown_scope() {
        let terminal = before_inventory_failure_status(
            TransferJobRef {
                id: TransferJobId(9),
                generation: TransferJobGeneration(1),
            },
            &TransferError::NotFound,
        );
        assert!(terminal.counts.is_complete());
        assert_eq!(terminal.unscanned_roots, 1);
        let message = terminal.message.unwrap();
        assert!(message.contains("0 copied, 0 skipped, 0 failed, 0 not started"));
        assert!(message.contains("unscanned scope is unknown"));
    }

    #[test]
    fn local_admission_checks_every_source_destination_pair() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("tree/sub")).unwrap();
        std::fs::create_dir_all(temp.path().join("a")).unwrap();
        let endpoint = LocalEndpoint::open(temp.path()).unwrap();
        let roots = vec![
            RootSpec {
                path: ScopedPath::from_names(
                    ["a"],
                    EndpointPlatform::Unix,
                    ScopedPath::DEFAULT_MAX_BYTES,
                )
                .unwrap(),
                basename: "tree".into(),
            },
            RootSpec {
                path: ScopedPath::from_names(
                    ["tree", "sub"],
                    EndpointPlatform::Unix,
                    ScopedPath::DEFAULT_MAX_BYTES,
                )
                .unwrap(),
                basename: "other".into(),
            },
        ];
        assert!(validate_local_admission(
            &endpoint,
            &roots,
            &endpoint,
            &DestinationMode::Container(ScopedPath::root()),
            &[],
        )
        .is_err());
    }
}

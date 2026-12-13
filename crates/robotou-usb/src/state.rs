use crate::{DeviceIncarnation, Endpoint, OperationId, UsbError, UsbErrorKind};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

/// Full ownership identity carried by every asynchronous completion.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseKey {
    pub instance: String,
    pub destination: String,
    pub generation: u64,
    pub operation: OperationId,
    pub incarnation: DeviceIncarnation,
}

/// Identity of one reducer-emitted operation. Sequence numbers are unique within an owner.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpId {
    pub owner: LeaseKey,
    pub sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    User,
    HostLost,
    HostSwitch,
    RemoteClose,
    AppDetach,
    Quit,
    KernelFailure,
    DeviceRemoved,
}

impl StopReason {
    fn is_user_intent(self) -> bool {
        matches!(
            self,
            Self::User | Self::HostSwitch | Self::RemoteClose | Self::AppDetach | Self::Quit
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreparationStage {
    Snapshot,
    Journal,
    Guardian,
    Endpoint,
    Host,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SudoFailure {
    WrongPassword,
    Policy(UsbError),
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SudoOutcome {
    Granted,
    Failed(SudoFailure),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreparationOutcome {
    Prepared,
    SudoRequired(Endpoint),
    Failed {
        stage: PreparationStage,
        reason: UsbError,
        /// The worker explicitly proved that no lock, endpoint, guardian, or journal was acquired.
        nothing_acquired: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteDetachOutcome {
    Detached,
    AlreadyEmpty,
    Failed(String),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReconcileOutcome {
    Clean,
    StillAttached,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LocalObligation {
    NotBound,
    Bound,
    Restored,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteObligation {
    NotAttached,
    Attaching,
    Attached,
    Clean,
    Unknown(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcquisitionScope {
    Prepared,
    Local,
    Remote,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnexpectedAcquisition {
    pub identity: LeaseKey,
    pub scope: AcquisitionScope,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreparedObligation {
    None,
    MayExist,
    Acquired,
    Released,
    Unknown,
}

/// Device presentation/lifecycle states from the approved state machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsbState {
    Available,
    Preparing,
    AwaitingSudo {
        endpoint: Endpoint,
        operation: OperationId,
    },
    Binding,
    Exported,
    Attaching,
    Attached,
    /// Cancellation was requested while the sole live operation is settling.
    Cancelling,
    Detaching,
    Restoring,
    Missing,
    Unavailable(UsbError),
    Failed(UsbError),
    RecoveryRequired(UsbError),
    WaitingForHost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EffectKind {
    Prepare,
    RequestSudo(Endpoint),
    ForgetCredential(Endpoint),
    DeclineSudo(Endpoint),
    Bind,
    ConnectExport,
    AttachRemote,
    ReleasePrepared,
    DetachRemote { deadline: Duration },
    ReconcileRemote,
    RestoreLocal,
    Recover,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum EffectClass {
    Prepare,
    RequestSudo,
    ForgetCredential,
    DeclineSudo,
    Bind,
    ConnectExport,
    AttachRemote,
    ReleasePrepared,
    DetachRemote,
    ReconcileRemote,
    RestoreLocal,
    Recover,
}

impl EffectKind {
    fn class(&self) -> EffectClass {
        match self {
            Self::Prepare => EffectClass::Prepare,
            Self::RequestSudo(_) => EffectClass::RequestSudo,
            Self::ForgetCredential(_) => EffectClass::ForgetCredential,
            Self::DeclineSudo(_) => EffectClass::DeclineSudo,
            Self::Bind => EffectClass::Bind,
            Self::ConnectExport => EffectClass::ConnectExport,
            Self::AttachRemote => EffectClass::AttachRemote,
            Self::ReleasePrepared => EffectClass::ReleasePrepared,
            Self::DetachRemote { .. } => EffectClass::DetachRemote,
            Self::ReconcileRemote => EffectClass::ReconcileRemote,
            Self::RestoreLocal => EffectClass::RestoreLocal,
            Self::Recover => EffectClass::Recover,
        }
    }

    fn is_remote_operation(&self) -> bool {
        matches!(
            self,
            Self::ConnectExport
                | Self::AttachRemote
                | Self::DetachRemote { .. }
                | Self::ReconcileRemote
        )
    }

    fn is_remote_acquisition(&self) -> bool {
        matches!(self, Self::AttachRemote)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationCoverage {
    pub local: u64,
    pub remote: u64,
}

/// One operation ledger entry. Abandoned entries are retained even after a late result is recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationRecord {
    pub kind: EffectKind,
    pub covers_generation: GenerationCoverage,
    pub abandoned: bool,
    pub late_result_recorded: bool,
}

/// Side effects are descriptions only; `reduce` never executes I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Operation { op: Box<OpId>, kind: EffectKind },
    CloseTransport { owner: Box<LeaseKey> },
    Reenumerate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    AttachRequested(LeaseKey),
    WaitForHost,
    BackendUnavailable(UsbError),
    HostRejected {
        key: LeaseKey,
        error: UsbError,
    },
    PreflightUnavailable {
        key: LeaseKey,
        error: UsbError,
    },
    PreparationResult {
        op: OpId,
        outcome: PreparationOutcome,
    },
    SudoResult {
        op: OpId,
        outcome: SudoOutcome,
    },
    CredentialForgotten(OpId),
    SudoDeclined(OpId),
    BindResult {
        op: OpId,
        result: Result<(), UsbError>,
    },
    ExportResult {
        op: OpId,
        result: Result<(), UsbError>,
    },
    AttachResult {
        op: OpId,
        result: Result<(), UsbError>,
    },
    PreparationReleased {
        op: OpId,
        result: Result<(), UsbError>,
    },
    DetachRequested,
    CancelRequested,
    Stop(StopReason),
    OwnerStopped {
        key: LeaseKey,
        reason: StopReason,
    },
    DeviceRemoved(LeaseKey),
    RemoteDetachResult {
        op: OpId,
        outcome: RemoteDetachOutcome,
    },
    RemoteReconciled {
        op: OpId,
        outcome: ReconcileOutcome,
    },
    RestoreResult {
        op: OpId,
        result: Result<(), UsbError>,
    },
    RecoveryResult {
        op: OpId,
        result: Result<(), UsbError>,
    },
    /// A deadline is an observation. Remote work is abandoned; local work remains live.
    OperationDeadline {
        op: OpId,
        deadline: Duration,
    },
    Retry,
}

/// Reducer metadata and the binding obligation ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lifecycle {
    pub state: UsbState,
    /// The only owner of this busid. It is retained until verified release.
    pub lease: Option<LeaseKey>,
    /// At most one non-abandoned entry is live. Abandoned entries are retained for late results.
    pub outstanding: HashMap<OpId, OperationRecord>,
    pub prepared: PreparedObligation,
    pub local: LocalObligation,
    pub remote: RemoteObligation,
    pub local_generation: u64,
    pub remote_generation: u64,
    pub unexpected_acquisitions: Vec<UnexpectedAcquisition>,
    pub protocol_violations: u64,
    pub reconcile_required: bool,
    /// Physical absence is an observation, not proof that persistent export state was disposed.
    pub device_absent: bool,
    pub cleanup_requested: Option<UsbState>,
    next_sequence: u64,
    failed_cleanup_step: bool,
    local_recovery_required: bool,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            state: UsbState::Available,
            lease: None,
            outstanding: HashMap::new(),
            prepared: PreparedObligation::None,
            local: LocalObligation::NotBound,
            remote: RemoteObligation::NotAttached,
            local_generation: 0,
            remote_generation: 0,
            unexpected_acquisitions: Vec::new(),
            protocol_violations: 0,
            reconcile_required: false,
            device_absent: false,
            cleanup_requested: None,
            next_sequence: 0,
            failed_cleanup_step: false,
            local_recovery_required: false,
        }
    }
}

const OPERATION_TIMEOUT: Duration = Duration::from_secs(5);
const CLEANUP_PENDING: &str = "cleanup for this device is still in progress";

fn invalid(state: &UsbState, event: &Event) -> UsbError {
    UsbError::new(
        UsbErrorKind::InvalidTransition,
        format!("event {event:?} is invalid while in {state:?}"),
    )
}

fn cleanup_target(reason: StopReason) -> UsbState {
    match reason {
        StopReason::User => UsbState::Available,
        StopReason::DeviceRemoved => UsbState::Missing,
        _ => UsbState::Failed(UsbError::new(
            UsbErrorKind::ConnectionLost,
            format!("USB lease stopped: {reason:?}"),
        )),
    }
}

fn result_op(event: &Event) -> Option<&OpId> {
    match event {
        Event::PreparationResult { op, .. }
        | Event::SudoResult { op, .. }
        | Event::CredentialForgotten(op)
        | Event::SudoDeclined(op)
        | Event::BindResult { op, .. }
        | Event::ExportResult { op, .. }
        | Event::AttachResult { op, .. }
        | Event::PreparationReleased { op, .. }
        | Event::RemoteDetachResult { op, .. }
        | Event::RemoteReconciled { op, .. }
        | Event::RestoreResult { op, .. }
        | Event::RecoveryResult { op, .. }
        | Event::OperationDeadline { op, .. } => Some(op),
        _ => None,
    }
}

fn event_acquisition(event: &Event) -> Option<AcquisitionScope> {
    match event {
        Event::PreparationResult {
            outcome: PreparationOutcome::Prepared,
            ..
        } => Some(AcquisitionScope::Prepared),
        Event::BindResult { result: Ok(()), .. } | Event::ExportResult { result: Ok(()), .. } => {
            Some(AcquisitionScope::Local)
        }
        Event::AttachResult { result: Ok(()), .. } => Some(AcquisitionScope::Remote),
        _ => None,
    }
}

fn expected_class(event: &Event) -> Option<EffectClass> {
    match event {
        Event::PreparationResult { .. } => Some(EffectClass::Prepare),
        Event::SudoResult { .. } => Some(EffectClass::RequestSudo),
        Event::CredentialForgotten(_) => Some(EffectClass::ForgetCredential),
        Event::SudoDeclined(_) => Some(EffectClass::DeclineSudo),
        Event::BindResult { .. } => Some(EffectClass::Bind),
        Event::ExportResult { .. } => Some(EffectClass::ConnectExport),
        Event::AttachResult { .. } => Some(EffectClass::AttachRemote),
        Event::PreparationReleased { .. } => Some(EffectClass::ReleasePrepared),
        Event::RemoteDetachResult { .. } => Some(EffectClass::DetachRemote),
        Event::RemoteReconciled { .. } => Some(EffectClass::ReconcileRemote),
        Event::RestoreResult { .. } => Some(EffectClass::RestoreLocal),
        Event::RecoveryResult { .. } => Some(EffectClass::Recover),
        Event::OperationDeadline { .. } => None,
        _ => None,
    }
}

fn live_op(lifecycle: &Lifecycle) -> Option<(&OpId, &OperationRecord)> {
    lifecycle
        .outstanding
        .iter()
        .find(|(_, record)| !record.abandoned && !record.late_result_recorded)
}

fn has_live_op(lifecycle: &Lifecycle) -> bool {
    live_op(lifecycle).is_some()
}

fn emit(lifecycle: &mut Lifecycle, effects: &mut Vec<Effect>, kind: EffectKind) {
    debug_assert!(
        !has_live_op(lifecycle),
        "sequential owner emitted concurrent work"
    );
    let Some(owner) = lifecycle.lease.clone() else {
        return;
    };
    lifecycle.next_sequence = lifecycle.next_sequence.saturating_add(1);
    let op = OpId {
        owner,
        sequence: lifecycle.next_sequence,
    };
    let record = OperationRecord {
        kind: kind.clone(),
        covers_generation: GenerationCoverage {
            local: lifecycle.local_generation,
            remote: lifecycle.remote_generation,
        },
        abandoned: false,
        late_result_recorded: false,
    };
    lifecycle.outstanding.insert(op.clone(), record);
    effects.push(Effect::Operation {
        op: Box::new(op),
        kind,
    });
}

fn released_obligations(lifecycle: &Lifecycle) -> bool {
    matches!(
        lifecycle.prepared,
        PreparedObligation::None | PreparedObligation::Released
    ) && matches!(
        lifecycle.local,
        LocalObligation::NotBound | LocalObligation::Restored
    ) && matches!(
        lifecycle.remote,
        RemoteObligation::NotAttached | RemoteObligation::Clean
    ) && !lifecycle.reconcile_required
        && lifecycle.unexpected_acquisitions.is_empty()
}

fn maybe_release(lifecycle: &mut Lifecycle, effects: &mut Vec<Effect>) {
    let unsettled_abandoned = lifecycle
        .outstanding
        .values()
        .any(|record| record.abandoned && !record.late_result_recorded);
    if has_live_op(lifecycle)
        || unsettled_abandoned
        || lifecycle.cleanup_requested.is_none()
        || !released_obligations(lifecycle)
    {
        return;
    }
    let target = lifecycle
        .cleanup_requested
        .take()
        .unwrap_or(UsbState::Available);
    lifecycle.state = target;
    lifecycle.lease = None;
    lifecycle.outstanding.clear();
    lifecycle.failed_cleanup_step = false;
    lifecycle.local_recovery_required = false;
    if matches!(lifecycle.state, UsbState::Missing) {
        effects.push(Effect::Reenumerate);
    }
}

fn progress(lifecycle: &mut Lifecycle, effects: &mut Vec<Effect>) {
    if has_live_op(lifecycle) || lifecycle.lease.is_none() {
        return;
    }

    if lifecycle.cleanup_requested.is_none() {
        return;
    }

    if lifecycle.failed_cleanup_step {
        return;
    }

    match lifecycle.prepared {
        PreparedObligation::MayExist
        | PreparedObligation::Acquired
        | PreparedObligation::Unknown => {
            lifecycle.state = UsbState::Cancelling;
            emit(lifecycle, effects, EffectKind::ReleasePrepared);
            return;
        }
        PreparedObligation::None | PreparedObligation::Released => {}
    }

    match lifecycle.local {
        LocalObligation::Bound | LocalObligation::Unknown => {
            lifecycle.state = UsbState::Restoring;
            let kind = if lifecycle.local_recovery_required {
                EffectKind::Recover
            } else {
                EffectKind::RestoreLocal
            };
            emit(lifecycle, effects, kind);
            return;
        }
        LocalObligation::NotBound | LocalObligation::Restored => {}
    }

    if lifecycle.reconcile_required || matches!(lifecycle.remote, RemoteObligation::Unknown(_)) {
        lifecycle.state = UsbState::Detaching;
        emit(lifecycle, effects, EffectKind::ReconcileRemote);
        return;
    }
    if matches!(
        lifecycle.remote,
        RemoteObligation::Attached | RemoteObligation::Attaching
    ) {
        lifecycle.state = UsbState::Detaching;
        emit(
            lifecycle,
            effects,
            EffectKind::DetachRemote {
                deadline: OPERATION_TIMEOUT,
            },
        );
        return;
    }

    maybe_release(lifecycle, effects);
}

fn request_cleanup(lifecycle: &mut Lifecycle, target: UsbState, effects: &mut Vec<Effect>) {
    lifecycle.cleanup_requested = Some(target);
    if !lifecycle.failed_cleanup_step {
        lifecycle.state = UsbState::Cancelling;
    }
    progress(lifecycle, effects);
}

fn bump_generation(lifecycle: &mut Lifecycle, scope: AcquisitionScope) -> u64 {
    match scope {
        AcquisitionScope::Prepared | AcquisitionScope::Local => {
            lifecycle.local_generation = lifecycle.local_generation.saturating_add(1);
            lifecycle.local_generation
        }
        AcquisitionScope::Remote => {
            lifecycle.remote_generation = lifecycle.remote_generation.saturating_add(1);
            lifecycle.remote_generation
        }
    }
}

fn protocol_violation(lifecycle: &mut Lifecycle, event: &Event, effects: &mut Vec<Effect>) {
    lifecycle.protocol_violations = lifecycle.protocol_violations.saturating_add(1);
    let Some(scope) = event_acquisition(event) else {
        return;
    };
    let Some(op) = result_op(event) else {
        return;
    };
    if lifecycle.lease.is_none() {
        lifecycle.lease = Some(op.owner.clone());
    }
    let generation = bump_generation(lifecycle, scope);
    lifecycle
        .unexpected_acquisitions
        .push(UnexpectedAcquisition {
            identity: op.owner.clone(),
            scope,
            generation,
        });
    let failure = UsbState::Failed(UsbError::new(
        UsbErrorKind::RecoveryRequired,
        "an unexpected operation reported acquiring USB resources",
    ));
    if lifecycle.cleanup_requested.is_none() {
        lifecycle.cleanup_requested = Some(failure);
    }
    lifecycle.state = UsbState::RecoveryRequired(UsbError::new(
        UsbErrorKind::RecoveryRequired,
        "an unexpected operation reported acquiring USB resources",
    ));
    match scope {
        AcquisitionScope::Prepared => {
            lifecycle.prepared = PreparedObligation::Unknown;
        }
        AcquisitionScope::Local => {
            lifecycle.local = LocalObligation::Unknown;
            lifecycle.local_recovery_required = true;
        }
        AcquisitionScope::Remote => {
            lifecycle.remote = RemoteObligation::Unknown(format!(
                "unexpected remote acquisition by operation {:?}",
                op.owner.operation
            ));
            lifecycle.reconcile_required = true;
        }
    }
    if !has_live_op(lifecycle) {
        progress(lifecycle, effects);
    }
}

fn coverage_matches(
    lifecycle: &Lifecycle,
    record: &OperationRecord,
    scope: AcquisitionScope,
) -> bool {
    match scope {
        AcquisitionScope::Prepared | AcquisitionScope::Local => {
            record.covers_generation.local == lifecycle.local_generation
        }
        AcquisitionScope::Remote => {
            record.covers_generation.remote == lifecycle.remote_generation
                && !lifecycle.outstanding.values().any(|outstanding| {
                    outstanding.abandoned
                        && !outstanding.late_result_recorded
                        && outstanding.kind.is_remote_acquisition()
                })
        }
    }
}

fn record_abandoned_result(lifecycle: &mut Lifecycle, event: &Event, record: &OperationRecord) {
    match event {
        Event::AttachResult { result: Ok(()), .. } => {
            bump_generation(lifecycle, AcquisitionScope::Remote);
            lifecycle.remote = RemoteObligation::Unknown(
                "an abandoned remote attachment reported a late acquisition".into(),
            );
            lifecycle.reconcile_required = true;
        }
        Event::AttachResult { result: Err(_), .. }
        | Event::ExportResult { .. }
        | Event::RemoteDetachResult { .. }
        | Event::RemoteReconciled { .. } => {
            lifecycle.remote = RemoteObligation::Unknown(format!(
                "late result from abandoned {:?} is not cleanup evidence",
                record.kind.class()
            ));
            lifecycle.reconcile_required = true;
        }
        _ => {}
    }
}

fn recovery_error(message: impl Into<String>) -> UsbError {
    UsbError::new(UsbErrorKind::RecoveryRequired, message)
}

/// Apply one lifecycle event without performing any I/O.
pub fn reduce(lifecycle: &Lifecycle, event: Event) -> Result<(Lifecycle, Vec<Effect>), UsbError> {
    let mut next = lifecycle.clone();
    let mut effects = Vec::new();

    if let Event::AttachRequested(key) = &event {
        if next.lease.as_ref() == Some(key) {
            return Ok((next, effects));
        }
        if next.lease.is_some() {
            return Err(UsbError::new(UsbErrorKind::Unavailable, CLEANUP_PENDING));
        }
    }

    let mut completed_record = None;
    if let Some(op) = result_op(&event) {
        let Some(record) = next.outstanding.get(op).cloned() else {
            protocol_violation(&mut next, &event, &mut effects);
            progress(&mut next, &mut effects);
            return Ok((next, effects));
        };

        if matches!(event, Event::OperationDeadline { .. }) {
            if record.abandoned || record.late_result_recorded {
                return Ok((next, effects));
            }
            if record.kind.is_remote_operation() {
                if let Some(entry) = next.outstanding.get_mut(op) {
                    entry.abandoned = true;
                }
                next.remote = RemoteObligation::Unknown(format!(
                    "remote operation {:?} passed its deadline",
                    record.kind.class()
                ));
                next.reconcile_required = true;
                if record.kind.is_remote_acquisition() {
                    bump_generation(&mut next, AcquisitionScope::Remote);
                }
                effects.push(Effect::CloseTransport {
                    owner: Box::new(op.owner.clone()),
                });
                if next.cleanup_requested.is_none() {
                    request_cleanup(
                        &mut next,
                        UsbState::Failed(UsbError::new(
                            UsbErrorKind::ConnectionLost,
                            "remote USB operation timed out",
                        )),
                        &mut effects,
                    );
                } else {
                    progress(&mut next, &mut effects);
                }
            } else {
                next.state = UsbState::RecoveryRequired(recovery_error(
                    "local USB operation timed out; waiting for its result",
                ));
                if next.cleanup_requested.is_none() {
                    next.cleanup_requested = Some(UsbState::Failed(recovery_error(
                        "local USB operation timed out",
                    )));
                }
            }
            return Ok((next, effects));
        }

        let class_matches =
            expected_class(&event).is_some_and(|expected| record.kind.class() == expected);
        if !class_matches {
            protocol_violation(&mut next, &event, &mut effects);
            progress(&mut next, &mut effects);
            return Ok((next, effects));
        }

        if record.abandoned {
            if !record.late_result_recorded {
                record_abandoned_result(&mut next, &event, &record);
                if let Some(entry) = next.outstanding.get_mut(op) {
                    entry.late_result_recorded = true;
                }
            }
            progress(&mut next, &mut effects);
            return Ok((next, effects));
        }

        next.outstanding.remove(op);
        completed_record = Some(record);
    }

    match event {
        Event::AttachRequested(key) => {
            let next_sequence = next.next_sequence;
            let protocol_violations = next.protocol_violations;
            next = Lifecycle {
                state: UsbState::Preparing,
                lease: Some(key),
                prepared: PreparedObligation::MayExist,
                next_sequence,
                protocol_violations,
                ..Lifecycle::default()
            };
            emit(&mut next, &mut effects, EffectKind::Prepare);
        }
        Event::WaitForHost if matches!(next.state, UsbState::Available) => {
            next.state = UsbState::WaitingForHost;
        }
        Event::BackendUnavailable(error)
            if matches!(next.state, UsbState::Available | UsbState::WaitingForHost) =>
        {
            next.state = UsbState::Unavailable(error);
        }
        Event::HostRejected { key, error } | Event::PreflightUnavailable { key, error }
            if next.lease.as_ref() == Some(&key) =>
        {
            request_cleanup(&mut next, UsbState::Failed(error), &mut effects);
        }
        Event::PreparationResult { outcome, .. } => match outcome {
            PreparationOutcome::Prepared => {
                bump_generation(&mut next, AcquisitionScope::Prepared);
                next.prepared = PreparedObligation::Acquired;
                if next.cleanup_requested.is_some() {
                    progress(&mut next, &mut effects);
                } else {
                    next.state = UsbState::Binding;
                    emit(&mut next, &mut effects, EffectKind::Bind);
                }
            }
            PreparationOutcome::SudoRequired(endpoint) => {
                next.prepared = PreparedObligation::MayExist;
                if next.cleanup_requested.is_some() {
                    emit(&mut next, &mut effects, EffectKind::DeclineSudo(endpoint));
                } else {
                    let operation = next.lease.as_ref().unwrap().operation;
                    next.state = UsbState::AwaitingSudo {
                        endpoint: endpoint.clone(),
                        operation,
                    };
                    emit(&mut next, &mut effects, EffectKind::RequestSudo(endpoint));
                }
            }
            PreparationOutcome::Failed {
                stage,
                reason,
                nothing_acquired,
            } => {
                let unexpected_preparation = next
                    .unexpected_acquisitions
                    .iter()
                    .any(|item| item.scope == AcquisitionScope::Prepared);
                next.prepared = if nothing_acquired && !unexpected_preparation {
                    PreparedObligation::None
                } else if unexpected_preparation {
                    PreparedObligation::Unknown
                } else {
                    bump_generation(&mut next, AcquisitionScope::Prepared);
                    PreparedObligation::MayExist
                };
                let error = UsbError::new(reason.kind, format!("{stage:?}: {}", reason.message));
                if next.cleanup_requested.is_none() {
                    next.cleanup_requested = Some(UsbState::Failed(error));
                }
                progress(&mut next, &mut effects);
            }
        },
        Event::SudoResult { outcome, .. } => {
            let endpoint = match completed_record.as_ref().map(|record| &record.kind) {
                Some(EffectKind::RequestSudo(endpoint)) => endpoint.clone(),
                _ => unreachable!("class-checked sudo result"),
            };
            match outcome {
                SudoOutcome::Granted => {
                    if next.cleanup_requested.is_some() {
                        progress(&mut next, &mut effects);
                    } else {
                        next.state = UsbState::Preparing;
                        emit(&mut next, &mut effects, EffectKind::Prepare);
                    }
                }
                SudoOutcome::Failed(SudoFailure::WrongPassword) => {
                    next.state = UsbState::Preparing;
                    emit(
                        &mut next,
                        &mut effects,
                        EffectKind::ForgetCredential(endpoint),
                    );
                }
                SudoOutcome::Failed(SudoFailure::Policy(error)) => {
                    request_cleanup(&mut next, UsbState::Failed(error), &mut effects);
                }
                SudoOutcome::Failed(SudoFailure::Cancelled) => {
                    request_cleanup(
                        &mut next,
                        UsbState::Failed(UsbError::new(UsbErrorKind::Cancelled, "sudo cancelled")),
                        &mut effects,
                    );
                }
            }
        }
        Event::CredentialForgotten(_) => {
            let endpoint = match completed_record.as_ref().map(|record| &record.kind) {
                Some(EffectKind::ForgetCredential(endpoint)) => endpoint.clone(),
                _ => unreachable!("class-checked credential result"),
            };
            if next.cleanup_requested.is_some() {
                progress(&mut next, &mut effects);
            } else {
                let operation = next.lease.as_ref().unwrap().operation;
                next.state = UsbState::AwaitingSudo {
                    endpoint: endpoint.clone(),
                    operation,
                };
                emit(&mut next, &mut effects, EffectKind::RequestSudo(endpoint));
            }
        }
        Event::SudoDeclined(_) => progress(&mut next, &mut effects),
        Event::BindResult { result, .. } => match result {
            Ok(()) => {
                bump_generation(&mut next, AcquisitionScope::Local);
                next.local = LocalObligation::Bound;
                if next.cleanup_requested.is_some() {
                    progress(&mut next, &mut effects);
                } else {
                    next.state = UsbState::Exported;
                    emit(&mut next, &mut effects, EffectKind::ConnectExport);
                }
            }
            Err(error) => {
                bump_generation(&mut next, AcquisitionScope::Local);
                next.local = LocalObligation::Unknown;
                next.local_recovery_required = false;
                if next.cleanup_requested.is_none() {
                    next.cleanup_requested = Some(UsbState::Failed(error));
                }
                progress(&mut next, &mut effects);
            }
        },
        Event::ExportResult { result, .. } => match result {
            Ok(()) if next.cleanup_requested.is_none() => {
                next.state = UsbState::Attaching;
                next.remote = RemoteObligation::Attaching;
                emit(&mut next, &mut effects, EffectKind::AttachRemote);
            }
            Ok(()) => progress(&mut next, &mut effects),
            Err(error) => {
                next.remote = RemoteObligation::Unknown(
                    "remote export connection failed and needs reconciliation".into(),
                );
                next.reconcile_required = true;
                if next.cleanup_requested.is_none() {
                    next.cleanup_requested = Some(UsbState::Failed(error));
                }
                progress(&mut next, &mut effects);
            }
        },
        Event::AttachResult { result, .. } => match result {
            Ok(()) => {
                bump_generation(&mut next, AcquisitionScope::Remote);
                next.remote = RemoteObligation::Attached;
                if next.cleanup_requested.is_some() {
                    progress(&mut next, &mut effects);
                } else {
                    next.state = UsbState::Attached;
                }
            }
            Err(error) => {
                bump_generation(&mut next, AcquisitionScope::Remote);
                next.remote = RemoteObligation::Unknown(
                    "remote attach failed and needs reconciliation".into(),
                );
                next.reconcile_required = true;
                if next.cleanup_requested.is_none() {
                    next.cleanup_requested = Some(UsbState::Failed(error));
                }
                progress(&mut next, &mut effects);
            }
        },
        Event::PreparationReleased { result, .. } => match result {
            Ok(())
                if coverage_matches(
                    &next,
                    completed_record.as_ref().unwrap(),
                    AcquisitionScope::Prepared,
                ) =>
            {
                next.prepared = PreparedObligation::Released;
                next.unexpected_acquisitions
                    .retain(|item| item.scope != AcquisitionScope::Prepared);
                progress(&mut next, &mut effects);
            }
            Ok(()) => {
                next.prepared = PreparedObligation::Unknown;
                progress(&mut next, &mut effects);
            }
            Err(error) => {
                next.prepared = PreparedObligation::Unknown;
                next.failed_cleanup_step = true;
                next.state = UsbState::RecoveryRequired(error);
            }
        },
        Event::DetachRequested | Event::CancelRequested => {
            if next.lease.is_none() {
                return Err(invalid(&next.state, &event));
            }
            let target = if matches!(next.state, UsbState::Attached) {
                UsbState::Available
            } else {
                UsbState::Failed(UsbError::new(
                    UsbErrorKind::Cancelled,
                    "USB forwarding cancelled after cleanup",
                ))
            };
            request_cleanup(&mut next, target, &mut effects);
        }
        Event::Stop(reason) if next.lease.is_some() && reason.is_user_intent() => {
            request_cleanup(&mut next, cleanup_target(reason), &mut effects);
        }
        Event::Stop(reason)
            if matches!(next.state, UsbState::WaitingForHost) && reason.is_user_intent() =>
        {
            next.state = UsbState::Available;
        }
        Event::OwnerStopped { key, reason } if next.lease.as_ref() == Some(&key) => {
            request_cleanup(&mut next, cleanup_target(reason), &mut effects);
        }
        Event::DeviceRemoved(key) if next.lease.as_ref() == Some(&key) => {
            next.device_absent = true;
            request_cleanup(&mut next, UsbState::Missing, &mut effects);
        }
        Event::RemoteDetachResult { outcome, .. } => {
            let record = completed_record.as_ref().unwrap();
            match outcome {
                RemoteDetachOutcome::Detached | RemoteDetachOutcome::AlreadyEmpty
                    if coverage_matches(&next, record, AcquisitionScope::Remote) =>
                {
                    next.remote = RemoteObligation::Clean;
                    next.reconcile_required = false;
                    next.unexpected_acquisitions
                        .retain(|item| item.scope != AcquisitionScope::Remote);
                }
                RemoteDetachOutcome::Detached | RemoteDetachOutcome::AlreadyEmpty => {
                    next.remote = RemoteObligation::Unknown(
                        "remote detach evidence did not cover the current generation".into(),
                    );
                    next.reconcile_required = true;
                }
                RemoteDetachOutcome::Failed(reason) => {
                    next.remote = RemoteObligation::Unknown(reason);
                    next.reconcile_required = true;
                }
                RemoteDetachOutcome::Unknown => {
                    next.remote =
                        RemoteObligation::Unknown("remote cleanup result is unknown".into());
                    next.reconcile_required = true;
                }
            }
            progress(&mut next, &mut effects);
        }
        Event::RemoteReconciled { outcome, .. } => {
            let record = completed_record.as_ref().unwrap();
            match outcome {
                ReconcileOutcome::Clean
                    if coverage_matches(&next, record, AcquisitionScope::Remote) =>
                {
                    next.remote = RemoteObligation::Clean;
                    next.reconcile_required = false;
                    next.unexpected_acquisitions
                        .retain(|item| item.scope != AcquisitionScope::Remote);
                    progress(&mut next, &mut effects);
                }
                ReconcileOutcome::Clean => {
                    next.remote = RemoteObligation::Unknown(
                        "remote reconciliation did not cover the current generation".into(),
                    );
                    next.reconcile_required = true;
                    progress(&mut next, &mut effects);
                }
                ReconcileOutcome::StillAttached => {
                    next.remote = RemoteObligation::Attached;
                    next.reconcile_required = false;
                    progress(&mut next, &mut effects);
                }
                ReconcileOutcome::Failed => {
                    next.remote = RemoteObligation::Unknown("remote reconciliation failed".into());
                    next.reconcile_required = true;
                    next.failed_cleanup_step = true;
                    next.state =
                        UsbState::RecoveryRequired(recovery_error("remote reconciliation failed"));
                }
            }
        }
        Event::RestoreResult { result, .. } => {
            let record = completed_record.as_ref().unwrap();
            match result {
                Ok(()) if coverage_matches(&next, record, AcquisitionScope::Local) => {
                    next.local = LocalObligation::Restored;
                    next.unexpected_acquisitions
                        .retain(|item| item.scope != AcquisitionScope::Local);
                    progress(&mut next, &mut effects);
                }
                Ok(()) => {
                    next.local = LocalObligation::Unknown;
                    next.failed_cleanup_step = true;
                    next.state = UsbState::RecoveryRequired(recovery_error(
                        "local restoration did not cover the current generation",
                    ));
                }
                Err(error) => {
                    next.local = LocalObligation::Unknown;
                    next.failed_cleanup_step = true;
                    next.state = UsbState::RecoveryRequired(error);
                }
            }
        }
        Event::RecoveryResult { result, .. } => {
            let record = completed_record.as_ref().unwrap();
            match result {
                Ok(()) if coverage_matches(&next, record, AcquisitionScope::Local) => {
                    next.local = LocalObligation::Restored;
                    next.local_recovery_required = false;
                    next.unexpected_acquisitions
                        .retain(|item| item.scope != AcquisitionScope::Local);
                    progress(&mut next, &mut effects);
                }
                Ok(()) => {
                    next.local = LocalObligation::Unknown;
                    next.failed_cleanup_step = true;
                    next.state = UsbState::RecoveryRequired(recovery_error(
                        "local recovery did not cover the current generation",
                    ));
                }
                Err(error) => {
                    next.local = LocalObligation::Unknown;
                    next.failed_cleanup_step = true;
                    next.state = UsbState::RecoveryRequired(error);
                }
            }
        }
        Event::Retry
            if next.lease.is_some()
                && !has_live_op(&next)
                && (matches!(next.state, UsbState::RecoveryRequired(_))
                    || next.failed_cleanup_step) =>
        {
            next.failed_cleanup_step = false;
            progress(&mut next, &mut effects);
        }
        Event::OperationDeadline { .. } => unreachable!("deadline returned above"),
        Event::Retry => return Err(invalid(&next.state, &event)),
        _ => return Err(invalid(&next.state, &event)),
    }

    progress(&mut next, &mut effects);
    Ok((next, effects))
}

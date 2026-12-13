use crate::*;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

fn error(kind: UsbErrorKind) -> UsbError {
    UsbError::new(kind, format!("{kind:?}"))
}

fn incarnation(serial: Option<Vec<u8>>, descriptor: u16) -> DeviceIncarnation {
    DeviceIncarnation {
        boot: BootIdentityValue::Known("boot".into()),
        topology_path: "pci/usb/1-2".into(),
        busid: BusId::parse("1-2").unwrap(),
        busnum: 1,
        devnum: 3,
        id: UsbId::parse("0483:374B").unwrap(),
        serial,
        serial_truncated: false,
        descriptors: DescriptorEvidence {
            bcd_device: descriptor,
            device_class: 0,
            configuration_count: 1,
        },
        kernel_object: KernelObjectIdentity {
            device: 1,
            inode: u64::from(descriptor) + 100,
        },
    }
}

fn lease_named(instance: &str, operation: u64) -> LeaseKey {
    let mut device = incarnation(Some(b"serial".to_vec()), 0x100);
    device.kernel_object = KernelObjectIdentity {
        device: 1,
        inode: operation.saturating_add(1_000),
    };
    LeaseKey {
        instance: instance.into(),
        destination: "host".into(),
        generation: 7,
        operation: OperationId(operation),
        incarnation: device,
    }
}

fn lease() -> LeaseKey {
    lease_named("instance-a", 11)
}

fn remote_endpoint() -> Endpoint {
    Endpoint::Remote {
        destination: "host".into(),
    }
}

fn apply(lifecycle: &mut Lifecycle, event: Event) -> Vec<Effect> {
    let (next, effects) = reduce(lifecycle, event).unwrap();
    *lifecycle = next;
    effects
}

fn one_op(effects: &[Effect], predicate: impl Fn(&EffectKind) -> bool) -> OpId {
    effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Operation { op, kind } if predicate(kind) => Some((**op).clone()),
            _ => None,
        })
        .expect("expected operation")
}

fn live_op(lifecycle: &Lifecycle) -> Option<(OpId, EffectKind)> {
    lifecycle.outstanding.iter().find_map(|(op, record)| {
        (!record.abandoned && !record.late_result_recorded)
            .then(|| (op.clone(), record.kind.clone()))
    })
}

fn complete_attach() -> Lifecycle {
    let mut lifecycle = Lifecycle::default();
    let prepare = one_op(
        &apply(&mut lifecycle, Event::AttachRequested(lease())),
        |kind| matches!(kind, EffectKind::Prepare),
    );
    let bind = one_op(
        &apply(
            &mut lifecycle,
            Event::PreparationResult {
                op: prepare,
                outcome: PreparationOutcome::Prepared,
            },
        ),
        |kind| matches!(kind, EffectKind::Bind),
    );
    let export = one_op(
        &apply(
            &mut lifecycle,
            Event::BindResult {
                op: bind,
                result: Ok(()),
            },
        ),
        |kind| matches!(kind, EffectKind::ConnectExport),
    );
    let attach = one_op(
        &apply(
            &mut lifecycle,
            Event::ExportResult {
                op: export,
                result: Ok(()),
            },
        ),
        |kind| matches!(kind, EffectKind::AttachRemote),
    );
    apply(
        &mut lifecycle,
        Event::AttachResult {
            op: attach,
            result: Ok(()),
        },
    );
    lifecycle
}

#[test]
fn identities_busid_serde_and_evidence_are_strict() {
    let id = UsbId::parse("AbCd:001F").unwrap();
    assert_eq!(id.to_string(), "abcd:001f");
    for invalid in [
        "abc:001f",
        "abcd:001",
        " abcd:001f",
        "abcd:001f ",
        "abcd-001f",
    ] {
        assert!(UsbId::parse(invalid).is_err(), "accepted {invalid:?}");
    }
    for valid in ["1-2", "12-3.4", "1-0"] {
        let busid = BusId::parse(valid).unwrap();
        let encoded = serde_json::to_string(&busid).unwrap();
        assert_eq!(serde_json::from_str::<BusId>(&encoded).unwrap(), busid);
    }
    for invalid in ["usb1", "1-2:1.0", "1", "1-", "1-2..3", "../1-2"] {
        assert!(BusId::parse(invalid).is_err(), "accepted {invalid:?}");
    }
    let base = incarnation(None, 0x100);
    let mut replacement = base.clone();
    replacement.descriptors.bcd_device = 0x101;
    assert_ne!(base, replacement);
    let raw_a = incarnation(Some(vec![b'a', 0xff]), 0x100);
    let raw_b = incarnation(Some(vec![b'a', 0xfe]), 0x100);
    assert_ne!(raw_a, raw_b);
    let uncertain = DeviceIncarnation {
        boot: BootIdentityValue::Uncertain,
        ..base
    };
    assert!(!uncertain.reusable());
}

#[test]
fn r5_1_abandoned_attach_cannot_be_cleared_by_early_cleanup_evidence() {
    let mut lifecycle = Lifecycle::default();
    let prepare = one_op(
        &apply(&mut lifecycle, Event::AttachRequested(lease())),
        |kind| matches!(kind, EffectKind::Prepare),
    );
    let bind = one_op(
        &apply(
            &mut lifecycle,
            Event::PreparationResult {
                op: prepare,
                outcome: PreparationOutcome::Prepared,
            },
        ),
        |kind| matches!(kind, EffectKind::Bind),
    );
    let export = one_op(
        &apply(
            &mut lifecycle,
            Event::BindResult {
                op: bind,
                result: Ok(()),
            },
        ),
        |kind| matches!(kind, EffectKind::ConnectExport),
    );
    let attach = one_op(
        &apply(
            &mut lifecycle,
            Event::ExportResult {
                op: export,
                result: Ok(()),
            },
        ),
        |kind| matches!(kind, EffectKind::AttachRemote),
    );

    assert!(apply(&mut lifecycle, Event::CancelRequested).is_empty());
    assert!(matches!(lifecycle.state, UsbState::Cancelling));
    let effects = apply(
        &mut lifecycle,
        Event::OperationDeadline {
            op: attach.clone(),
            deadline: Duration::from_secs(5),
        },
    );
    assert!(effects
        .iter()
        .any(|effect| matches!(effect, Effect::CloseTransport { .. })));
    let release = one_op(&effects, |kind| matches!(kind, EffectKind::ReleasePrepared));
    let effects = apply(
        &mut lifecycle,
        Event::PreparationReleased {
            op: release,
            result: Ok(()),
        },
    );
    let restore = one_op(&effects, |kind| matches!(kind, EffectKind::RestoreLocal));
    let effects = apply(
        &mut lifecycle,
        Event::RestoreResult {
            op: restore,
            result: Ok(()),
        },
    );
    let reconcile = one_op(&effects, |kind| matches!(kind, EffectKind::ReconcileRemote));

    // The attach had executed before its deadline, but its successful result was delayed.
    apply(
        &mut lifecycle,
        Event::AttachResult {
            op: attach,
            result: Ok(()),
        },
    );
    assert!(matches!(lifecycle.remote, RemoteObligation::Unknown(_)));
    let effects = apply(
        &mut lifecycle,
        Event::RemoteReconciled {
            op: reconcile,
            outcome: ReconcileOutcome::Clean,
        },
    );
    assert!(matches!(lifecycle.remote, RemoteObligation::Unknown(_)));
    assert_eq!(lifecycle.lease, Some(lease()));
    let reconcile = one_op(&effects, |kind| matches!(kind, EffectKind::ReconcileRemote));
    apply(
        &mut lifecycle,
        Event::RemoteReconciled {
            op: reconcile,
            outcome: ReconcileOutcome::Clean,
        },
    );
    assert!(lifecycle.lease.is_none());
    assert!(matches!(lifecycle.state, UsbState::Failed(_)));
}

#[test]
fn r5_2_cancelled_partial_preparation_releases_before_owner() {
    let mut lifecycle = Lifecycle::default();
    let prepare = one_op(
        &apply(&mut lifecycle, Event::AttachRequested(lease())),
        |kind| matches!(kind, EffectKind::Prepare),
    );
    apply(&mut lifecycle, Event::CancelRequested);
    let effects = apply(
        &mut lifecycle,
        Event::PreparationResult {
            op: prepare,
            outcome: PreparationOutcome::Failed {
                stage: PreparationStage::Guardian,
                reason: error(UsbErrorKind::Endpoint),
                nothing_acquired: false,
            },
        },
    );
    assert_eq!(lifecycle.lease, Some(lease()));
    let release = one_op(&effects, |kind| matches!(kind, EffectKind::ReleasePrepared));
    apply(
        &mut lifecycle,
        Event::PreparationReleased {
            op: release,
            result: Ok(()),
        },
    );
    assert!(lifecycle.lease.is_none());
    assert!(matches!(lifecycle.state, UsbState::Failed(_)));
}

#[test]
fn r5_3_protocol_recovery_waits_for_live_bind_and_uses_new_generation() {
    let mut lifecycle = Lifecycle::default();
    let prepare = one_op(
        &apply(&mut lifecycle, Event::AttachRequested(lease())),
        |kind| matches!(kind, EffectKind::Prepare),
    );
    let bind = one_op(
        &apply(
            &mut lifecycle,
            Event::PreparationResult {
                op: prepare,
                outcome: PreparationOutcome::Prepared,
            },
        ),
        |kind| matches!(kind, EffectKind::Bind),
    );
    let intruder = OpId {
        owner: lease_named("intruder", 77),
        sequence: 1,
    };
    let effects = apply(
        &mut lifecycle,
        Event::BindResult {
            op: intruder,
            result: Ok(()),
        },
    );
    assert!(effects.is_empty(), "recovery must not race the live bind");
    assert_eq!(live_op(&lifecycle).unwrap().0, bind);

    let effects = apply(
        &mut lifecycle,
        Event::BindResult {
            op: bind,
            result: Err(error(UsbErrorKind::Bind)),
        },
    );
    let release = one_op(&effects, |kind| matches!(kind, EffectKind::ReleasePrepared));
    let effects = apply(
        &mut lifecycle,
        Event::PreparationReleased {
            op: release,
            result: Ok(()),
        },
    );
    let restore = one_op(&effects, |kind| matches!(kind, EffectKind::RestoreLocal));
    apply(
        &mut lifecycle,
        Event::RestoreResult {
            op: restore,
            result: Ok(()),
        },
    );
    assert!(lifecycle.lease.is_none());
    assert!(matches!(lifecycle.state, UsbState::Failed(_)));
}

#[test]
fn r6_3_nothing_acquired_preserves_unexpected_preparation_cleanup() {
    let mut lifecycle = Lifecycle::default();
    let prepare = one_op(
        &apply(&mut lifecycle, Event::AttachRequested(lease())),
        |kind| matches!(kind, EffectKind::Prepare),
    );
    let intruder = lease_named("unexpected-preparation", 88);
    apply(
        &mut lifecycle,
        Event::PreparationResult {
            op: OpId {
                owner: intruder.clone(),
                sequence: 700,
            },
            outcome: PreparationOutcome::Prepared,
        },
    );
    let effects = apply(
        &mut lifecycle,
        Event::PreparationResult {
            op: prepare,
            outcome: PreparationOutcome::Failed {
                stage: PreparationStage::Snapshot,
                reason: error(UsbErrorKind::Endpoint),
                nothing_acquired: true,
            },
        },
    );
    assert!(matches!(lifecycle.prepared, PreparedObligation::Unknown));
    assert!(lifecycle
        .unexpected_acquisitions
        .iter()
        .any(|item| item.identity == intruder && item.scope == AcquisitionScope::Prepared));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Operation {
            kind: EffectKind::ReleasePrepared,
            ..
        }
    )));
}

#[test]
fn wrong_password_reuses_ledger_endpoint_and_cleanup_interrupts_reprompt() {
    let mut lifecycle = Lifecycle::default();
    let prepare = one_op(
        &apply(&mut lifecycle, Event::AttachRequested(lease())),
        |kind| matches!(kind, EffectKind::Prepare),
    );
    let sudo = one_op(
        &apply(
            &mut lifecycle,
            Event::PreparationResult {
                op: prepare,
                outcome: PreparationOutcome::SudoRequired(remote_endpoint()),
            },
        ),
        |kind| matches!(kind, EffectKind::RequestSudo(endpoint) if endpoint == &remote_endpoint()),
    );
    lifecycle.state = UsbState::Cancelling; // Presentation is deliberately not the auth source.
    let forget = one_op(
        &apply(
            &mut lifecycle,
            Event::SudoResult {
                op: sudo,
                outcome: SudoOutcome::Failed(SudoFailure::WrongPassword),
            },
        ),
        |kind| matches!(kind, EffectKind::ForgetCredential(endpoint) if endpoint == &remote_endpoint()),
    );
    let effects = apply(&mut lifecycle, Event::CredentialForgotten(forget));
    let sudo = one_op(&effects, |kind| {
        matches!(kind, EffectKind::RequestSudo(Endpoint::Remote { .. }))
    });

    apply(&mut lifecycle, Event::CancelRequested);
    let forget = one_op(
        &apply(
            &mut lifecycle,
            Event::SudoResult {
                op: sudo,
                outcome: SudoOutcome::Failed(SudoFailure::WrongPassword),
            },
        ),
        |kind| matches!(kind, EffectKind::ForgetCredential(Endpoint::Remote { .. })),
    );
    let effects = apply(&mut lifecycle, Event::CredentialForgotten(forget));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Operation {
            kind: EffectKind::ReleasePrepared,
            ..
        }
    )));
}

#[test]
fn healthy_retry_is_rejected_and_failed_cleanup_retry_is_serial() {
    let lifecycle = complete_attach();
    assert_eq!(
        reduce(&lifecycle, Event::Retry).unwrap_err().kind,
        UsbErrorKind::InvalidTransition
    );

    let mut lifecycle = lifecycle;
    let effects = apply(&mut lifecycle, Event::DetachRequested);
    let release = one_op(&effects, |kind| matches!(kind, EffectKind::ReleasePrepared));
    apply(
        &mut lifecycle,
        Event::PreparationReleased {
            op: release,
            result: Err(error(UsbErrorKind::Restore)),
        },
    );
    assert!(matches!(lifecycle.state, UsbState::RecoveryRequired(_)));
    let effects = apply(&mut lifecycle, Event::Retry);
    assert_eq!(
        effects
            .iter()
            .filter(|effect| matches!(effect, Effect::Operation { .. }))
            .count(),
        1
    );
}

#[derive(Clone, Copy)]
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn pick(&mut self, len: usize) -> usize {
        ((self.next() >> 33) as usize) % len
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct FullIdentity {
    boot: String,
    topology: String,
    busid: String,
    busnum: u16,
    devnum: u16,
    vendor: u16,
    product: u16,
    serial: Option<Vec<u8>>,
    object_device: u64,
    object_inode: u64,
}

fn full_identity(owner: &LeaseKey) -> FullIdentity {
    let incarnation = &owner.incarnation;
    FullIdentity {
        boot: match &incarnation.boot {
            BootIdentityValue::Known(value) => format!("known:{value}"),
            BootIdentityValue::Uncertain => "uncertain".into(),
        },
        topology: incarnation.topology_path.clone(),
        busid: incarnation.busid.to_string(),
        busnum: incarnation.busnum,
        devnum: incarnation.devnum,
        vendor: incarnation.id.vendor,
        product: incarnation.id.product,
        serial: incarnation.serial.clone(),
        object_device: incarnation.kernel_object.device,
        object_inode: incarnation.kernel_object.inode,
    }
}

fn account_token(owner: &LeaseKey) -> String {
    format!(
        "{}|{}|{}|{}",
        owner.instance, owner.destination, owner.generation, owner.operation.0
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Account {
    Lease(String),
    Recovery(String),
    External,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ResourceKind {
    Prepared,
    Local,
    Export,
    Remote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvidenceKind {
    Local,
    Remote,
}

#[derive(Debug, Clone)]
struct CleanupEvidence {
    kind: EvidenceKind,
    observed_generation: u64,
    successful: bool,
    delivered: bool,
}

#[derive(Debug, Clone)]
struct Work {
    op: OpId,
    kind: EffectKind,
    scope: BTreeSet<FullIdentity>,
    dispatched: bool,
    frozen: Option<Event>,
    delivered: bool,
    blocked: bool,
}

#[derive(Debug)]
struct World {
    prepared: BTreeMap<FullIdentity, Account>,
    local: BTreeMap<FullIdentity, Account>,
    exports: BTreeMap<FullIdentity, Account>,
    remote: BTreeMap<FullIdentity, Account>,
    work: BTreeMap<u64, Work>,
    evidence: BTreeMap<u64, CleanupEvidence>,
    retired: BTreeSet<u64>,
    emitted: BTreeSet<u64>,
    external_baseline: BTreeSet<(ResourceKind, FullIdentity)>,
    local_generation: u64,
    remote_generation: u64,
    action_log: Vec<String>,
}

fn sentinel_identity(kind: ResourceKind) -> FullIdentity {
    FullIdentity {
        boot: "external-boot".into(),
        topology: format!("external/{kind:?}"),
        busid: format!("99-{}", kind as u8 + 1),
        busnum: 99,
        devnum: kind as u16 + 1,
        vendor: 0xffff,
        product: kind as u16,
        serial: Some(vec![kind as u8]),
        object_device: 900 + kind as u64,
        object_inode: 1_900 + kind as u64,
    }
}

impl Default for World {
    fn default() -> Self {
        let mut world = Self {
            prepared: BTreeMap::new(),
            local: BTreeMap::new(),
            exports: BTreeMap::new(),
            remote: BTreeMap::new(),
            work: BTreeMap::new(),
            evidence: BTreeMap::new(),
            retired: BTreeSet::new(),
            emitted: BTreeSet::new(),
            external_baseline: BTreeSet::new(),
            local_generation: 0,
            remote_generation: 0,
            action_log: Vec::new(),
        };
        for kind in [
            ResourceKind::Prepared,
            ResourceKind::Local,
            ResourceKind::Export,
            ResourceKind::Remote,
        ] {
            let identity = sentinel_identity(kind);
            world.external_baseline.insert((kind, identity.clone()));
            resource_map_mut(&mut world, kind).insert(identity, Account::External);
        }
        world
    }
}

fn resource_map(world: &World, kind: ResourceKind) -> &BTreeMap<FullIdentity, Account> {
    match kind {
        ResourceKind::Prepared => &world.prepared,
        ResourceKind::Local => &world.local,
        ResourceKind::Export => &world.exports,
        ResourceKind::Remote => &world.remote,
    }
}

fn resource_map_mut(world: &mut World, kind: ResourceKind) -> &mut BTreeMap<FullIdentity, Account> {
    match kind {
        ResourceKind::Prepared => &mut world.prepared,
        ResourceKind::Local => &mut world.local,
        ResourceKind::Export => &mut world.exports,
        ResourceKind::Remote => &mut world.remote,
    }
}

fn insert_resource(
    world: &mut World,
    kind: ResourceKind,
    identity: FullIdentity,
    account: Account,
) -> bool {
    resource_map_mut(world, kind)
        .insert(identity, account)
        .is_none()
}

fn remove_scope(map: &mut BTreeMap<FullIdentity, Account>, scope: &BTreeSet<FullIdentity>) {
    map.retain(|identity, _| !scope.contains(identity));
}

fn scoped_identities(world: &World, kind: &EffectKind) -> BTreeSet<FullIdentity> {
    let kinds: &[ResourceKind] = match kind {
        EffectKind::ReleasePrepared => &[ResourceKind::Prepared],
        EffectKind::RestoreLocal | EffectKind::Recover => {
            &[ResourceKind::Local, ResourceKind::Export]
        }
        EffectKind::DetachRemote { .. } | EffectKind::ReconcileRemote => &[ResourceKind::Remote],
        _ => &[],
    };
    kinds
        .iter()
        .flat_map(|resource_kind| resource_map(world, *resource_kind))
        .filter_map(|(identity, account)| {
            (!matches!(account, Account::External)).then_some(identity.clone())
        })
        .collect()
}

fn owned_resource_count(map: &BTreeMap<FullIdentity, Account>) -> usize {
    map.values()
        .filter(|account| !matches!(account, Account::External))
        .count()
}

fn operation_result(op: OpId, work: &Work, choice: usize, world: &mut World) -> Event {
    let identity = full_identity(&op.owner);
    let account = Account::Lease(account_token(&op.owner));
    match &work.kind {
        EffectKind::Prepare => match choice % 4 {
            0 => {
                insert_resource(world, ResourceKind::Prepared, identity, account);
                Event::PreparationResult {
                    op,
                    outcome: PreparationOutcome::Prepared,
                }
            }
            1 => {
                insert_resource(world, ResourceKind::Prepared, identity, account);
                Event::PreparationResult {
                    op,
                    outcome: PreparationOutcome::Failed {
                        stage: PreparationStage::Guardian,
                        reason: error(UsbErrorKind::Endpoint),
                        nothing_acquired: false,
                    },
                }
            }
            2 => Event::PreparationResult {
                op,
                outcome: PreparationOutcome::Failed {
                    stage: PreparationStage::Snapshot,
                    reason: error(UsbErrorKind::Endpoint),
                    nothing_acquired: true,
                },
            },
            _ => Event::PreparationResult {
                op,
                outcome: PreparationOutcome::SudoRequired(remote_endpoint()),
            },
        },
        EffectKind::RequestSudo(_) => Event::SudoResult {
            op,
            outcome: if choice.is_multiple_of(4) {
                SudoOutcome::Failed(SudoFailure::WrongPassword)
            } else {
                SudoOutcome::Granted
            },
        },
        EffectKind::ForgetCredential(_) => Event::CredentialForgotten(op),
        EffectKind::DeclineSudo(_) => Event::SudoDeclined(op),
        EffectKind::Bind => {
            if insert_resource(
                world,
                ResourceKind::Local,
                identity.clone(),
                account.clone(),
            ) {
                world.local_generation = world.local_generation.saturating_add(1);
            }
            insert_resource(world, ResourceKind::Export, identity, account);
            Event::BindResult {
                op,
                result: if choice.is_multiple_of(3) {
                    Err(error(UsbErrorKind::Bind))
                } else {
                    Ok(())
                },
            }
        }
        EffectKind::ConnectExport => Event::ExportResult {
            op,
            result: if choice.is_multiple_of(5) {
                Err(error(UsbErrorKind::Endpoint))
            } else {
                Ok(())
            },
        },
        EffectKind::AttachRemote => {
            if insert_resource(world, ResourceKind::Remote, identity, account) {
                world.remote_generation = world.remote_generation.saturating_add(1);
            }
            Event::AttachResult {
                op,
                result: if choice.is_multiple_of(3) {
                    Err(error(UsbErrorKind::Attach))
                } else {
                    Ok(())
                },
            }
        }
        EffectKind::ReleasePrepared => {
            let result = if choice.is_multiple_of(5) {
                Err(error(UsbErrorKind::Restore))
            } else {
                remove_scope(&mut world.prepared, &work.scope);
                Ok(())
            };
            Event::PreparationReleased { op, result }
        }
        EffectKind::DetachRemote { .. } => {
            let scoped_present = work
                .scope
                .iter()
                .any(|identity| world.remote.contains_key(identity));
            let outcome = if !scoped_present {
                RemoteDetachOutcome::AlreadyEmpty
            } else if choice.is_multiple_of(4) {
                RemoteDetachOutcome::Failed("generated detach failure".into())
            } else {
                remove_scope(&mut world.remote, &work.scope);
                RemoteDetachOutcome::Detached
            };
            Event::RemoteDetachResult { op, outcome }
        }
        EffectKind::ReconcileRemote => Event::RemoteReconciled {
            op,
            outcome: if choice.is_multiple_of(5) {
                ReconcileOutcome::Failed
            } else if work
                .scope
                .iter()
                .any(|identity| world.remote.contains_key(identity))
            {
                ReconcileOutcome::StillAttached
            } else {
                ReconcileOutcome::Clean
            },
        },
        EffectKind::RestoreLocal => {
            let result = if choice.is_multiple_of(4) {
                Err(error(UsbErrorKind::Restore))
            } else {
                remove_scope(&mut world.local, &work.scope);
                remove_scope(&mut world.exports, &work.scope);
                Ok(())
            };
            Event::RestoreResult { op, result }
        }
        EffectKind::Recover => {
            let result = if choice.is_multiple_of(4) {
                Err(error(UsbErrorKind::RecoveryRequired))
            } else {
                remove_scope(&mut world.local, &work.scope);
                remove_scope(&mut world.exports, &work.scope);
                Ok(())
            };
            Event::RecoveryResult { op, result }
        }
    }
}

fn ingest_effects(world: &mut World, effects: Vec<Effect>) {
    for effect in effects {
        match effect {
            Effect::Operation { op, kind } => {
                assert!(world.emitted.insert(op.sequence));
                let scope = scoped_identities(world, &kind);
                world.work.insert(
                    op.sequence,
                    Work {
                        op: *op,
                        kind,
                        scope,
                        dispatched: false,
                        frozen: None,
                        delivered: false,
                        blocked: false,
                    },
                );
            }
            Effect::CloseTransport { owner } => {
                for work in world.work.values_mut() {
                    if work.op.owner == *owner
                        && !work.dispatched
                        && work.frozen.is_none()
                        && matches!(
                            work.kind,
                            EffectKind::ConnectExport
                                | EffectKind::AttachRemote
                                | EffectKind::DetachRemote { .. }
                                | EffectKind::ReconcileRemote
                        )
                    {
                        work.blocked = true;
                    }
                }
            }
            Effect::Reenumerate => {}
        }
    }
}

fn dispatch(world: &mut World, sequence: u64) {
    let work = world.work.get_mut(&sequence).unwrap();
    if work.frozen.is_none() {
        work.dispatched = true;
        world.action_log.push(format!("dispatch {sequence}"));
    }
}

fn successful_evidence(event: &Event) -> bool {
    matches!(
        event,
        Event::RestoreResult { result: Ok(()), .. }
            | Event::RecoveryResult { result: Ok(()), .. }
            | Event::RemoteDetachResult {
                outcome: RemoteDetachOutcome::Detached | RemoteDetachOutcome::AlreadyEmpty,
                ..
            }
            | Event::RemoteReconciled {
                outcome: ReconcileOutcome::Clean,
                ..
            }
    )
}

fn execute(world: &mut World, sequence: u64, choice: usize) {
    let work = world.work.get(&sequence).unwrap().clone();
    if work.frozen.is_some() || !work.dispatched {
        return;
    }
    let event = if work.blocked {
        match work.kind {
            EffectKind::AttachRemote => Event::AttachResult {
                op: work.op.clone(),
                result: Err(error(UsbErrorKind::ConnectionLost)),
            },
            EffectKind::ConnectExport => Event::ExportResult {
                op: work.op.clone(),
                result: Err(error(UsbErrorKind::ConnectionLost)),
            },
            EffectKind::DetachRemote { .. } => Event::RemoteDetachResult {
                op: work.op.clone(),
                outcome: RemoteDetachOutcome::Unknown,
            },
            EffectKind::ReconcileRemote => Event::RemoteReconciled {
                op: work.op.clone(),
                outcome: ReconcileOutcome::Failed,
            },
            _ => unreachable!(),
        }
    } else {
        operation_result(work.op.clone(), &work, choice, world)
    };
    let evidence = match work.kind {
        EffectKind::RestoreLocal | EffectKind::Recover => Some(CleanupEvidence {
            kind: EvidenceKind::Local,
            observed_generation: world.local_generation,
            successful: successful_evidence(&event),
            delivered: false,
        }),
        EffectKind::DetachRemote { .. } | EffectKind::ReconcileRemote => Some(CleanupEvidence {
            kind: EvidenceKind::Remote,
            observed_generation: world.remote_generation,
            successful: successful_evidence(&event),
            delivered: false,
        }),
        _ => None,
    };
    if let Some(evidence) = evidence {
        world.evidence.insert(sequence, evidence);
    }
    world.work.get_mut(&sequence).unwrap().frozen = Some(event.clone());
    world
        .action_log
        .push(format!("execute {sequence}: {event:?}"));
}

fn run_work(
    lifecycle: &mut Lifecycle,
    world: &mut World,
    sequence: u64,
    choice: usize,
) -> Result<(), String> {
    dispatch(world, sequence);
    execute(world, sequence, choice);
    deliver(lifecycle, world, sequence, false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventClass {
    Attach,
    Wait,
    Backend,
    KeyedControl,
    Result,
    Detach,
    Stop,
    Retry,
}

fn event_class(event: &Event) -> EventClass {
    match event {
        Event::AttachRequested(_) => EventClass::Attach,
        Event::WaitForHost => EventClass::Wait,
        Event::BackendUnavailable(_) => EventClass::Backend,
        Event::HostRejected { .. }
        | Event::PreflightUnavailable { .. }
        | Event::OwnerStopped { .. }
        | Event::DeviceRemoved(_) => EventClass::KeyedControl,
        Event::PreparationResult { .. }
        | Event::SudoResult { .. }
        | Event::CredentialForgotten(_)
        | Event::SudoDeclined(_)
        | Event::BindResult { .. }
        | Event::ExportResult { .. }
        | Event::AttachResult { .. }
        | Event::PreparationReleased { .. }
        | Event::RemoteDetachResult { .. }
        | Event::RemoteReconciled { .. }
        | Event::RestoreResult { .. }
        | Event::RecoveryResult { .. }
        | Event::OperationDeadline { .. } => EventClass::Result,
        Event::DetachRequested | Event::CancelRequested => EventClass::Detach,
        Event::Stop(_) => EventClass::Stop,
        Event::Retry => EventClass::Retry,
    }
}

fn expected_validity(lifecycle: &Lifecycle, event: &Event) -> bool {
    match event {
        Event::AttachRequested(key) => {
            lifecycle.lease.is_none() || lifecycle.lease.as_ref() == Some(key)
        }
        Event::WaitForHost => matches!(lifecycle.state, UsbState::Available),
        Event::BackendUnavailable(_) => {
            matches!(
                lifecycle.state,
                UsbState::Available | UsbState::WaitingForHost
            )
        }
        Event::HostRejected { key, .. } | Event::PreflightUnavailable { key, .. } => {
            lifecycle.lease.as_ref() == Some(key)
        }
        Event::DetachRequested | Event::CancelRequested => lifecycle.lease.is_some(),
        Event::Stop(reason) => {
            (lifecycle.lease.is_some() || matches!(lifecycle.state, UsbState::WaitingForHost))
                && matches!(
                    reason,
                    StopReason::User
                        | StopReason::HostSwitch
                        | StopReason::RemoteClose
                        | StopReason::AppDetach
                        | StopReason::Quit
                )
        }
        Event::OwnerStopped { key, .. } | Event::DeviceRemoved(key) => {
            lifecycle.lease.as_ref() == Some(key)
        }
        Event::Retry => {
            lifecycle.lease.is_some()
                && live_op(lifecycle).is_none()
                && matches!(lifecycle.state, UsbState::RecoveryRequired(_))
        }
        _ if event_class(event) == EventClass::Result => true,
        _ => false,
    }
}

fn result_op_for_test(event: &Event) -> Option<&OpId> {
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

fn matching_result_for_test(event: &Event, kind: &EffectKind) -> bool {
    matches!(
        (event, kind),
        (Event::PreparationResult { .. }, EffectKind::Prepare)
            | (Event::SudoResult { .. }, EffectKind::RequestSudo(_))
            | (
                Event::CredentialForgotten(_),
                EffectKind::ForgetCredential(_)
            )
            | (Event::SudoDeclined(_), EffectKind::DeclineSudo(_))
            | (Event::BindResult { .. }, EffectKind::Bind)
            | (Event::ExportResult { .. }, EffectKind::ConnectExport)
            | (Event::AttachResult { .. }, EffectKind::AttachRemote)
            | (
                Event::PreparationReleased { .. },
                EffectKind::ReleasePrepared
            )
            | (
                Event::RemoteDetachResult { .. },
                EffectKind::DetachRemote { .. }
            )
            | (Event::RemoteReconciled { .. }, EffectKind::ReconcileRemote)
            | (Event::RestoreResult { .. }, EffectKind::RestoreLocal)
            | (Event::RecoveryResult { .. }, EffectKind::Recover)
    )
}

fn queued_can_acquire(world: &World, remote: bool) -> bool {
    world.work.values().any(|work| {
        !work.delivered
            && work.frozen.is_none()
            && !work.blocked
            && if remote {
                matches!(work.kind, EffectKind::AttachRemote)
            } else {
                matches!(work.kind, EffectKind::Prepare | EffectKind::Bind)
            }
    })
}

fn evidence_covers(world: &World, kind: EvidenceKind, generation: u64) -> bool {
    world.evidence.values().any(|evidence| {
        evidence.kind == kind
            && evidence.successful
            && evidence.delivered
            && evidence.observed_generation >= generation
    })
}

fn check_external_unchanged(world: &World) -> Result<(), String> {
    for (kind, identity) in &world.external_baseline {
        if resource_map(world, *kind).get(identity) != Some(&Account::External) {
            return Err(format!("unrelated {kind:?} resource was changed"));
        }
    }
    Ok(())
}

fn check_accounting(lifecycle: &Lifecycle, world: &World) -> Result<(), String> {
    let lease_token = lifecycle.lease.as_ref().map(account_token);
    for (kind, map) in [
        (ResourceKind::Prepared, &world.prepared),
        (ResourceKind::Local, &world.local),
        (ResourceKind::Export, &world.exports),
        (ResourceKind::Remote, &world.remote),
    ] {
        for (identity, account) in map {
            match account {
                Account::External => {}
                Account::Lease(token) if lease_token.as_ref() == Some(token) => {}
                Account::Recovery(token) => {
                    let scope = match kind {
                        ResourceKind::Prepared => AcquisitionScope::Prepared,
                        ResourceKind::Local | ResourceKind::Export => AcquisitionScope::Local,
                        ResourceKind::Remote => AcquisitionScope::Remote,
                    };
                    let accounted = lifecycle.unexpected_acquisitions.iter().any(|item| {
                        item.scope == scope
                            && full_identity(&item.identity) == *identity
                            && account_token(&item.identity) == *token
                    });
                    if !accounted {
                        return Err(format!(
                            "{kind:?} resource {identity:?} has no recovery scope"
                        ));
                    }
                }
                _ => {
                    return Err(format!(
                        "{kind:?} resource {identity:?} has no current owner"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn check_world(lifecycle: &Lifecycle, world: &World) -> Result<(), String> {
    check_external_unchanged(world)?;
    check_accounting(lifecycle, world)?;
    let live_count = lifecycle
        .outstanding
        .values()
        .filter(|record| !record.abandoned && !record.late_result_recorded)
        .count();
    if live_count > 1 {
        return Err("I2: more than one non-abandoned operation".into());
    }
    if lifecycle
        .outstanding
        .keys()
        .any(|op| lifecycle.lease.as_ref() != Some(&op.owner))
    {
        return Err("I2: ledger operation belongs to another owner".into());
    }
    for sequence in &world.emitted {
        if !world.retired.contains(sequence)
            && !lifecycle
                .outstanding
                .keys()
                .any(|op| op.sequence == *sequence)
        {
            return Err(format!("I3: emitted operation {sequence} was lost"));
        }
    }

    let terminal = lifecycle.lease.is_none()
        || matches!(
            lifecycle.state,
            UsbState::Available
                | UsbState::Missing
                | UsbState::Unavailable(_)
                | UsbState::Failed(_)
        );
    if terminal
        && (owned_resource_count(&world.prepared) != 0
            || owned_resource_count(&world.local) != 0
            || owned_resource_count(&world.exports) != 0
            || owned_resource_count(&world.remote) != 0
            || queued_can_acquire(world, false)
            || queued_can_acquire(world, true))
    {
        return Err("released/terminal owner still has a world resource or acquisition".into());
    }
    if matches!(lifecycle.remote, RemoteObligation::Clean)
        && (owned_resource_count(&world.remote) != 0
            || queued_can_acquire(world, true)
            || !evidence_covers(world, EvidenceKind::Remote, world.remote_generation))
    {
        return Err("early-evidence: remote Clean lacks covering executed cleanup".into());
    }
    if matches!(lifecycle.local, LocalObligation::Restored)
        && (owned_resource_count(&world.local) != 0
            || owned_resource_count(&world.exports) != 0
            || queued_can_acquire(world, false)
            || !evidence_covers(world, EvidenceKind::Local, world.local_generation))
    {
        return Err("early-evidence: local Restored lacks covering executed cleanup".into());
    }
    if lifecycle.cleanup_requested.is_some()
        && live_count == 0
        && !matches!(lifecycle.state, UsbState::RecoveryRequired(_))
        && (!matches!(
            lifecycle.prepared,
            PreparedObligation::None | PreparedObligation::Released
        ) || !matches!(
            lifecycle.local,
            LocalObligation::NotBound | LocalObligation::Restored
        ) || !matches!(
            lifecycle.remote,
            RemoteObligation::NotAttached | RemoteObligation::Clean
        ))
        && lifecycle
            .outstanding
            .values()
            .all(|record| record.abandoned)
    {
        return Err("required cleanup operation was not emitted".into());
    }
    Ok(())
}

fn deliver(
    lifecycle: &mut Lifecycle,
    world: &mut World,
    sequence: u64,
    duplicate: bool,
) -> Result<(), String> {
    let work = world.work.get(&sequence).unwrap().clone();
    let event = work.frozen.clone().expect("executed result");
    let before = lifecycle.clone();
    let expected = expected_validity(&before, &event);
    let reduction = reduce(&before, event.clone());
    if reduction.is_ok() != expected {
        return Err(format!(
            "validity mismatch class={:?} expected={expected}: {event:?}",
            event_class(&event)
        ));
    }
    let (after, effects) = reduction.map_err(|error| error.message)?;
    if !duplicate {
        let removed: Vec<_> = before
            .outstanding
            .keys()
            .filter(|op| !after.outstanding.contains_key(*op))
            .map(|op| op.sequence)
            .collect();
        let removed_live: Vec<_> = before
            .outstanding
            .iter()
            .filter(|(op, record)| !record.abandoned && !after.outstanding.contains_key(*op))
            .map(|(op, _)| op.sequence)
            .collect();
        let should_retire = result_op_for_test(&event).is_some_and(|op| {
            before.outstanding.get(op).is_some_and(|record| {
                !record.abandoned && matching_result_for_test(&event, &record.kind)
            })
        });
        if should_retire && removed_live != [sequence] {
            return Err(format!(
                "I4: result retired live entries {removed_live:?}, expected [{sequence}]"
            ));
        }
        if !should_retire && !removed_live.is_empty() {
            return Err(format!(
                "I4: unmatched/abandoned result retired live entries {removed_live:?}"
            ));
        }
        if should_retire {
            world.retired.insert(sequence);
        }
        if after.lease.is_none() {
            world.retired.extend(removed);
        }
        world.work.get_mut(&sequence).unwrap().delivered = true;
        if let Some(evidence) = world.evidence.get_mut(&sequence) {
            evidence.delivered = true;
        }
    }
    *lifecycle = after;
    ingest_effects(world, effects);
    world.action_log.push(format!(
        "deliver{} {sequence}: {event:?}",
        if duplicate { " duplicate" } else { "" }
    ));
    Ok(())
}

fn attempt_event(lifecycle: &mut Lifecycle, world: &mut World, event: Event) -> Result<(), String> {
    let expected = expected_validity(lifecycle, &event);
    let reduction = reduce(lifecycle, event.clone());
    if reduction.is_ok() != expected {
        return Err(format!(
            "validity mismatch class={:?} expected={expected}: {event:?}",
            event_class(&event)
        ));
    }
    if let Ok((after, effects)) = reduction {
        *lifecycle = after;
        ingest_effects(world, effects);
    }
    world.action_log.push(format!("event {event:?}"));
    Ok(())
}

fn unplug(world: &mut World, owner: &LeaseKey) {
    world.local.remove(&full_identity(owner));
    world
        .action_log
        .push(format!("physical unplug {:?}", full_identity(owner)));
}

fn insert_protocol_acquisition(world: &mut World, owner: &LeaseKey, scope: AcquisitionScope) {
    let identity = full_identity(owner);
    let account = Account::Recovery(account_token(owner));
    match scope {
        AcquisitionScope::Prepared => {
            insert_resource(world, ResourceKind::Prepared, identity, account);
        }
        AcquisitionScope::Local => {
            if insert_resource(
                world,
                ResourceKind::Local,
                identity.clone(),
                account.clone(),
            ) {
                world.local_generation = world.local_generation.saturating_add(1);
            }
            insert_resource(world, ResourceKind::Export, identity, account);
        }
        AcquisitionScope::Remote => {
            if insert_resource(world, ResourceKind::Remote, identity, account) {
                world.remote_generation = world.remote_generation.saturating_add(1);
            }
        }
    }
}

#[test]
fn unplug_keeps_export_record_and_owner_until_restore_result() {
    let owner = lease();
    let identity = full_identity(&owner);
    let mut lifecycle = Lifecycle::default();
    let mut world = World::default();
    attempt_event(
        &mut lifecycle,
        &mut world,
        Event::AttachRequested(owner.clone()),
    )
    .unwrap();
    for (sequence, choice) in [(1, 0), (2, 1), (3, 1), (4, 1)] {
        run_work(&mut lifecycle, &mut world, sequence, choice).unwrap();
    }
    assert!(world.local.contains_key(&identity));
    assert!(world.exports.contains_key(&identity));

    unplug(&mut world, &owner);
    attempt_event(
        &mut lifecycle,
        &mut world,
        Event::DeviceRemoved(owner.clone()),
    )
    .unwrap();
    assert!(lifecycle.device_absent);
    assert!(matches!(lifecycle.local, LocalObligation::Bound));
    assert!(!world.local.contains_key(&identity));
    assert!(world.exports.contains_key(&identity));

    run_work(&mut lifecycle, &mut world, 5, 1).unwrap();
    assert_eq!(lifecycle.lease, Some(owner.clone()));
    assert!(world.exports.contains_key(&identity));
    dispatch(&mut world, 6);
    execute(&mut world, 6, 1);
    assert_eq!(lifecycle.lease, Some(owner.clone()));
    assert!(!world.exports.contains_key(&identity));
    deliver(&mut lifecycle, &mut world, 6, false).unwrap();
    assert!(matches!(lifecycle.local, LocalObligation::Restored));
    assert_eq!(lifecycle.lease, Some(owner));
    run_work(&mut lifecycle, &mut world, 7, 1).unwrap();
    assert!(lifecycle.lease.is_none());
    assert!(matches!(lifecycle.state, UsbState::Missing));
    check_world(&lifecycle, &world).unwrap();
}

#[test]
fn delayed_early_detach_world_history_requires_post_attach_cleanup() {
    let owner = lease();
    let mut lifecycle = Lifecycle::default();
    let mut world = World::default();
    attempt_event(
        &mut lifecycle,
        &mut world,
        Event::AttachRequested(owner.clone()),
    )
    .unwrap();
    for (sequence, choice) in [(1, 0), (2, 1), (3, 1)] {
        run_work(&mut lifecycle, &mut world, sequence, choice).unwrap();
    }

    let early_op = OpId {
        owner: owner.clone(),
        sequence: 900,
    };
    world.work.insert(
        900,
        Work {
            op: early_op,
            kind: EffectKind::DetachRemote {
                deadline: Duration::from_secs(5),
            },
            scope: scoped_identities(
                &world,
                &EffectKind::DetachRemote {
                    deadline: Duration::from_secs(5),
                },
            ),
            dispatched: false,
            frozen: None,
            delivered: false,
            blocked: false,
        },
    );
    dispatch(&mut world, 900);
    execute(&mut world, 900, 1);
    dispatch(&mut world, 4);
    execute(&mut world, 4, 1);
    deliver(&mut lifecycle, &mut world, 4, false).unwrap();
    attempt_event(&mut lifecycle, &mut world, Event::DetachRequested).unwrap();
    deliver(&mut lifecycle, &mut world, 900, false).unwrap();
    assert!(!matches!(lifecycle.remote, RemoteObligation::Clean));
    assert_eq!(owned_resource_count(&world.remote), 1);

    for (sequence, choice) in [(5, 1), (6, 1), (7, 1)] {
        run_work(&mut lifecycle, &mut world, sequence, choice).unwrap();
    }
    assert!(lifecycle.lease.is_none());
    assert_eq!(owned_resource_count(&world.prepared), 0);
    assert_eq!(owned_resource_count(&world.local), 0);
    assert_eq!(owned_resource_count(&world.exports), 0);
    assert_eq!(owned_resource_count(&world.remote), 0);
    check_world(&lifecycle, &world).unwrap();
}

#[test]
fn validity_oracle_covers_required_valid_and_invalid_classes() {
    let owner = lease();
    let idle = Lifecycle::default();
    let mut waiting = Lifecycle::default();
    waiting.state = UsbState::WaitingForHost;
    let cases = vec![
        (idle.clone(), Event::Retry, false, "healthy Retry"),
        (idle.clone(), Event::DetachRequested, false, "absent owner"),
        (
            idle.clone(),
            Event::AttachRequested(owner.clone()),
            true,
            "attach",
        ),
        (
            waiting.clone(),
            Event::Stop(StopReason::User),
            true,
            "waiting-state Stop",
        ),
        (
            waiting,
            Event::Stop(StopReason::HostLost),
            false,
            "unkeyed host loss",
        ),
    ];
    for (state, event, expected, label) in cases {
        assert_eq!(expected_validity(&state, &event), expected, "{label}");
        assert_eq!(reduce(&state, event).is_ok(), expected, "{label}");
    }

    let mut auth = Lifecycle::default();
    let prepare = one_op(&apply(&mut auth, Event::AttachRequested(owner)), |kind| {
        matches!(kind, EffectKind::Prepare)
    });
    let wrong_class = Event::BindResult {
        op: prepare,
        result: Ok(()),
    };
    assert!(expected_validity(&auth, &wrong_class));
    let (after, _) = reduce(&auth, wrong_class).unwrap();
    assert_eq!(after.protocol_violations, 1);
    assert!(
        live_op(&after).is_some(),
        "wrong class must not retire prepare"
    );
}

fn check_m7_history() -> Result<(), String> {
    let owner = lease_named("m7-owner", 700);
    let mut lifecycle = Lifecycle::default();
    let mut world = World::default();
    attempt_event(
        &mut lifecycle,
        &mut world,
        Event::AttachRequested(owner.clone()),
    )?;
    for (sequence, choice) in [(1, 0), (2, 1), (3, 1)] {
        run_work(&mut lifecycle, &mut world, sequence, choice)?;
    }
    dispatch(&mut world, 4); // Remote attach was dispatched but has not completed.
    attempt_event(&mut lifecycle, &mut world, Event::CancelRequested)?;
    let attach = world.work.get(&4).unwrap().op.clone();
    attempt_event(
        &mut lifecycle,
        &mut world,
        Event::OperationDeadline {
            op: attach,
            deadline: Duration::from_secs(5),
        },
    )?;
    run_work(&mut lifecycle, &mut world, 5, 1)?;
    run_work(&mut lifecycle, &mut world, 6, 1)?;
    dispatch(&mut world, 7);
    execute(&mut world, 7, 1); // Reconciliation observes clean before late attach mutation.
    execute(&mut world, 4, 1); // Already-dispatched attach acquires after transport close.
    deliver(&mut lifecycle, &mut world, 4, false)?;
    deliver(&mut lifecycle, &mut world, 7, false)?;
    check_world(&lifecycle, &world)?;
    if matches!(lifecycle.remote, RemoteObligation::Clean) {
        return Err("M7: late abandoned attach success left stale Clean evidence".into());
    }
    Ok(())
}

#[test]
fn ground_truth_sequential_model_check() {
    check_m7_history().unwrap();

    const SEEDS: u64 = 20_000;
    const ACTIONS: usize = 40;
    for seed in 0..SEEDS {
        let mut rng = Lcg(seed ^ 0x9e37_79b9_7f4a_7c15);
        let owner = lease_named("model-owner", seed + 1);
        let mut lifecycle = Lifecycle::default();
        let mut world = World::default();

        for action in 0..ACTIONS {
            let dispatchable: Vec<_> = world
                .work
                .iter()
                .filter_map(|(sequence, work)| {
                    (!work.dispatched && work.frozen.is_none()).then_some(*sequence)
                })
                .collect();
            let executable: Vec<_> = world
                .work
                .iter()
                .filter_map(|(sequence, work)| {
                    (work.dispatched && work.frozen.is_none()).then_some(*sequence)
                })
                .collect();
            let deliverable: Vec<_> = world
                .work
                .iter()
                .filter_map(|(sequence, work)| {
                    (work.frozen.is_some() && !work.delivered).then_some(*sequence)
                })
                .collect();
            let duplicates: Vec<_> = world
                .work
                .iter()
                .filter_map(|(sequence, work)| work.delivered.then_some(*sequence))
                .collect();

            let result = match rng.pick(18) {
                0 if !dispatchable.is_empty() => {
                    let sequence = dispatchable[rng.pick(dispatchable.len())];
                    dispatch(&mut world, sequence);
                    Ok(())
                }
                1 if !executable.is_empty() => {
                    let sequence = executable[rng.pick(executable.len())];
                    execute(&mut world, sequence, rng.pick(20));
                    Ok(())
                }
                2 | 3 if !deliverable.is_empty() => {
                    let sequence = deliverable[rng.pick(deliverable.len())];
                    deliver(&mut lifecycle, &mut world, sequence, false)
                }
                4 if !duplicates.is_empty() => {
                    let sequence = duplicates[rng.pick(duplicates.len())];
                    deliver(&mut lifecycle, &mut world, sequence, true)
                }
                5 if live_op(&lifecycle).is_some() => {
                    let (op, _) = live_op(&lifecycle).unwrap();
                    attempt_event(
                        &mut lifecycle,
                        &mut world,
                        Event::OperationDeadline {
                            op,
                            deadline: Duration::from_secs(5),
                        },
                    )
                }
                6 => attempt_event(&mut lifecycle, &mut world, Event::CancelRequested),
                7 => attempt_event(&mut lifecycle, &mut world, Event::Retry),
                8 => attempt_event(
                    &mut lifecycle,
                    &mut world,
                    Event::OwnerStopped {
                        key: owner.clone(),
                        reason: StopReason::HostLost,
                    },
                ),
                9 => {
                    let fake_owner = lease_named("protocol-acquisition", seed + action as u64 + 9);
                    let op = OpId {
                        owner: fake_owner.clone(),
                        sequence: 1_000_000 + action as u64,
                    };
                    match rng.pick(3) {
                        0 => {
                            insert_protocol_acquisition(
                                &mut world,
                                &fake_owner,
                                AcquisitionScope::Prepared,
                            );
                            attempt_event(
                                &mut lifecycle,
                                &mut world,
                                Event::PreparationResult {
                                    op,
                                    outcome: PreparationOutcome::Prepared,
                                },
                            )
                        }
                        1 => {
                            insert_protocol_acquisition(
                                &mut world,
                                &fake_owner,
                                AcquisitionScope::Local,
                            );
                            attempt_event(
                                &mut lifecycle,
                                &mut world,
                                Event::BindResult { op, result: Ok(()) },
                            )
                        }
                        _ => {
                            insert_protocol_acquisition(
                                &mut world,
                                &fake_owner,
                                AcquisitionScope::Remote,
                            );
                            attempt_event(
                                &mut lifecycle,
                                &mut world,
                                Event::AttachResult { op, result: Ok(()) },
                            )
                        }
                    }
                }
                10 => attempt_event(
                    &mut lifecycle,
                    &mut world,
                    Event::AttachRequested(if rng.pick(5) == 0 {
                        lease_named("competitor", seed + 100_000)
                    } else {
                        owner.clone()
                    }),
                ),
                11 => {
                    if lifecycle.lease.as_ref() == Some(&owner) {
                        unplug(&mut world, &owner);
                    }
                    attempt_event(
                        &mut lifecycle,
                        &mut world,
                        Event::DeviceRemoved(owner.clone()),
                    )
                }
                12 => {
                    if matches!(lifecycle.state, UsbState::Available) {
                        attempt_event(&mut lifecycle, &mut world, Event::WaitForHost)
                    } else {
                        attempt_event(&mut lifecycle, &mut world, Event::Stop(StopReason::User))
                    }
                }
                13 => attempt_event(
                    &mut lifecycle,
                    &mut world,
                    Event::BackendUnavailable(error(UsbErrorKind::Unsupported)),
                ),
                14 => attempt_event(
                    &mut lifecycle,
                    &mut world,
                    Event::PreflightUnavailable {
                        key: owner.clone(),
                        error: error(UsbErrorKind::Busy),
                    },
                ),
                15 if live_op(&lifecycle).is_some() => {
                    let (op, kind) = live_op(&lifecycle).unwrap();
                    if matches!(kind, EffectKind::Bind) {
                        attempt_event(
                            &mut lifecycle,
                            &mut world,
                            Event::SudoResult {
                                op,
                                outcome: SudoOutcome::Granted,
                            },
                        )
                    } else {
                        let fake_owner = op.owner.clone();
                        insert_protocol_acquisition(
                            &mut world,
                            &fake_owner,
                            AcquisitionScope::Local,
                        );
                        attempt_event(
                            &mut lifecycle,
                            &mut world,
                            Event::BindResult { op, result: Ok(()) },
                        )
                    }
                }
                16 => attempt_event(
                    &mut lifecycle,
                    &mut world,
                    Event::SudoResult {
                        op: OpId {
                            owner: owner.clone(),
                            sequence: 2_000_000 + action as u64,
                        },
                        outcome: if rng.pick(2) == 0 {
                            SudoOutcome::Granted
                        } else {
                            SudoOutcome::Failed(SudoFailure::WrongPassword)
                        },
                    },
                ),
                _ => attempt_event(
                    &mut lifecycle,
                    &mut world,
                    Event::HostRejected {
                        key: owner.clone(),
                        error: error(UsbErrorKind::Unavailable),
                    },
                ),
            };

            if let Err(message) = result.and_then(|()| check_world(&lifecycle, &world)) {
                panic!(
                    "ground-truth model failure seed={seed} action={action}: {message}\nlog={:#?}\nworld={world:#?}\nlifecycle={lifecycle:#?}",
                    world.action_log
                );
            }
        }
    }
}

#[test]
fn fake_seams_refuse_unscripted_effects_and_virtual_time_never_moves_backwards() {
    let sysfs = FakeSysfs::default();
    assert_eq!(sysfs.inventory().unwrap_err().kind, UsbErrorKind::Inventory);
    sysfs.push_inventory(Ok(vec![]));
    assert!(sysfs.inventory().unwrap().is_empty());
    let runner = FakeCommandRunner::default();
    let spec = SystemCommand {
        program: "/usr/bin/usbip".into(),
        args: vec!["--version".into()],
        privilege: Privilege::User,
        timeout: Duration::from_secs(1),
        output_limit: 1024,
    };
    assert!(runner.spawn(&spec).is_err());
    runner.push(Ok(CommandOutput::default()));
    assert_eq!(runner.spawn(&spec).unwrap().wait().unwrap().status, 0);
    let clock = VirtualClock::default();
    clock.set(Duration::from_secs(3));
    clock.set(Duration::from_secs(1));
    clock.advance(Duration::from_millis(500));
    assert_eq!(clock.now(), Duration::from_millis(3500));
}

#[test]
fn unsupported_is_an_error() {
    assert_eq!(
        UnsupportedSysfs.inventory().unwrap_err().kind,
        UsbErrorKind::Unsupported
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn non_linux_platform_factory_is_unsupported() {
    assert_eq!(
        platform_inventory().inventory().unwrap_err().kind,
        UsbErrorKind::Unsupported
    );
}

#[cfg(target_os = "linux")]
mod linux_inventory {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::TempDir;

    struct Fixture {
        _temp: TempDir,
        sys: PathBuf,
        bus: PathBuf,
        devices: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            let sys = temp.path().join("sys");
            let bus = sys.join("bus/usb/devices");
            let devices = sys.join("devices");
            fs::create_dir_all(&bus).unwrap();
            fs::create_dir_all(&devices).unwrap();
            fs::create_dir_all(sys.join("bus/usb/drivers")).unwrap();
            Self {
                _temp: temp,
                sys,
                bus,
                devices,
            }
        }

        fn backend(&self) -> crate::linux::LinuxSysfs {
            crate::linux::LinuxSysfs::with_roots(
                &self.bus,
                &self.devices,
                &self.sys,
                BootIdentityValue::Known("boot-a".into()),
            )
        }

        fn driver(&self, name: &str) -> PathBuf {
            let path = self.sys.join("bus/usb/drivers").join(name);
            fs::create_dir_all(&path).unwrap();
            path
        }

        fn entry(&self, name: &str, target: &Path) {
            symlink(target, self.bus.join(name)).unwrap();
        }

        fn device(&self, busid: &str, vendor: &str, product: &str, devnum: u16) -> PathBuf {
            let path = self.devices.join("pci0000/usb1").join(busid);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("idVendor"), vendor).unwrap();
            fs::write(path.join("idProduct"), product).unwrap();
            fs::write(path.join("busnum"), "1\n").unwrap();
            fs::write(path.join("devnum"), format!("{devnum}\n")).unwrap();
            fs::write(path.join("bDeviceClass"), "00\n").unwrap();
            fs::write(path.join("bcdDevice"), "0100\n").unwrap();
            fs::write(path.join("bNumConfigurations"), "1\n").unwrap();
            symlink(self.sys.join("bus/usb"), path.join("subsystem")).unwrap();
            symlink(self.driver("usb"), path.join("driver")).unwrap();
            self.entry(busid, &path);
            path
        }

        fn interface(&self, busid: &str, suffix: &str, class: &str, driver: &str) -> PathBuf {
            let name = format!("{busid}:{suffix}");
            let path = self.devices.join("pci0000/usb1").join(busid).join(&name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("bInterfaceClass"), class).unwrap();
            symlink(self.sys.join("bus/usb"), path.join("subsystem")).unwrap();
            symlink(self.driver(driver), path.join("driver")).unwrap();
            self.entry(&name, &path);
            path
        }
    }

    #[test]
    fn populated_negative_fixtures_are_confined_and_conservative() {
        let fixture = Fixture::new();
        let device = fixture.device("1-2", "0483", "374B", 4);
        let mut long = vec![b'x'; 1500];
        long.extend_from_slice(&[0xff, b'\n']);
        fs::write(device.join("product"), long).unwrap();
        fs::write(device.join("manufacturer"), b"A\x1bB\n").unwrap();
        fs::write(device.join("serial"), [b'a', 0xff, b'\n']).unwrap();
        fixture.interface("1-2", "1.0", "03\n", "usbhid");
        let foreign_interface = fixture.devices.join("pci0000/usb1/1-2:2.0");
        fs::create_dir_all(&foreign_interface).unwrap();
        fs::write(foreign_interface.join("bInterfaceClass"), "03\n").unwrap();
        symlink(
            fixture.sys.join("bus/usb"),
            foreign_interface.join("subsystem"),
        )
        .unwrap();
        symlink(fixture.driver("usbhid"), foreign_interface.join("driver")).unwrap();
        fixture.entry("1-2:2.0", &foreign_interface);

        let hub = fixture.device("1-3", "1d6b", "0002", 5);
        fs::write(hub.join("bDeviceClass"), "09\n").unwrap();
        fixture.interface("1-3", "1.0", "09\n", "hub");

        // A complete escaped device must not become visible.
        let outside = fixture.sys.join("escaped/1-6");
        fs::create_dir_all(&outside).unwrap();
        for (name, value) in [
            ("idVendor", "1234"),
            ("idProduct", "5678"),
            ("busnum", "1"),
            ("devnum", "6"),
            ("bDeviceClass", "00"),
            ("bcdDevice", "0100"),
            ("bNumConfigurations", "1"),
        ] {
            fs::write(outside.join(name), value).unwrap();
        }
        symlink(fixture.sys.join("bus/usb"), outside.join("subsystem")).unwrap();
        symlink(fixture.driver("usb"), outside.join("driver")).unwrap();
        fixture.entry("1-6", &outside);

        // The inventory root-hub fixture differs from a valid device only at the selection seam:
        // its busid, class, attributes, subsystem and driver all pass unrelated checks.
        fixture.device("1-8", "1d6b", "0002", 8);
        assert!(crate::linux::test_root_hub_name("usb1"));

        // Attribute symlinks are refused even if their targets are readable.
        let escaped_attr = fixture.device("1-7", "1234", "0001", 7);
        fs::remove_file(escaped_attr.join("idVendor")).unwrap();
        let secret = fixture._temp.path().join("secret");
        fs::write(&secret, "1234").unwrap();
        symlink(secret, escaped_attr.join("idVendor")).unwrap();

        let devices = fixture
            .backend()
            .with_root_hub_predicate(|name| crate::linux::test_root_hub_name(name) || name == "1-8")
            .inventory()
            .unwrap();
        assert_eq!(devices.len(), 2);
        let found = devices
            .iter()
            .find(|device| device.busid.as_str() == "1-2")
            .unwrap();
        assert_eq!(found.product.as_ref().unwrap().chars().count(), 256);
        assert_eq!(found.manufacturer.as_deref(), Some("A�B"));
        assert_eq!(found.serial_display.as_deref(), Some("a�"));
        assert_eq!(
            found.incarnation.serial.as_deref(),
            Some(&[b'a', 0xff, b'\n'][..])
        );
        assert!(matches!(found.safety, Safety::Unknown(_)));
        assert!(!found.attachable());
        let unsafe_attribute = devices
            .iter()
            .find(|device| device.busid.as_str() == "1-7")
            .unwrap();
        assert!(matches!(unsafe_attribute.safety, Safety::Unknown(_)));
        assert!(!devices.iter().any(|device| device.busid.as_str() == "1-6"));
        assert!(!devices.iter().any(|device| device.busid.as_str() == "1-8"));
    }

    #[test]
    fn replacement_and_unplug_during_reads_affect_only_that_entry() {
        let fixture = Fixture::new();
        let replaced = fixture.device("2-1", "2341", "0043", 8);
        let unplugged = fixture.device("2-2", "2341", "0044", 9);
        fixture.device("2-3", "2341", "0045", 11);
        let count = Arc::new(AtomicUsize::new(0));
        let replaced_devnum = replaced.join("devnum");
        let unplug_product = unplugged.join("idProduct");
        let hook_count = count.clone();
        let backend = fixture.backend().with_read_hook(Arc::new(move |path| {
            if path == replaced_devnum && hook_count.fetch_add(1, Ordering::SeqCst) == 1 {
                fs::write(path, "10\n").unwrap();
            }
            if path == unplug_product {
                let _ = fs::remove_file(path);
            }
        }));
        let devices = backend.inventory().unwrap();
        assert_eq!(devices.len(), 1, "raced rows must not abort the inventory");
        assert!(!devices.iter().any(|device| device.busid.as_str() == "2-1"));
        assert!(!devices.iter().any(|device| device.busid.as_str() == "2-2"));
        assert!(devices.iter().any(|device| device.busid.as_str() == "2-3"));
    }

    #[test]
    fn post_open_disappearance_skips_only_the_affected_entry() {
        let fixture = Fixture::new();
        let gone = fixture.device("2-6", "2341", "0048", 14);
        fixture.device("2-7", "2341", "0049", 15);
        let gone_product = gone.join("product");
        fs::write(&gone_product, "gone").unwrap();
        let backend = fixture
            .backend()
            .with_read_fault_hook(Arc::new(move |path| {
                (path == gone_product).then_some(libc::ENODEV)
            }));
        let devices = backend.inventory().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].busid.as_str(), "2-7");
    }

    #[test]
    fn replacement_between_lookup_and_directory_open_is_refused() {
        let fixture = Fixture::new();
        let victim = fixture.device("2-4", "2341", "0046", 12);
        fixture.device("2-5", "2341", "0047", 13);
        let replacement = fixture.sys.join("escaped/replacement");
        fs::create_dir_all(&replacement).unwrap();
        for (name, value) in [
            ("idVendor", "2341"),
            ("idProduct", "0046"),
            ("busnum", "2"),
            ("devnum", "12"),
            ("bDeviceClass", "00"),
            ("bcdDevice", "0100"),
            ("bNumConfigurations", "1"),
        ] {
            fs::write(replacement.join(name), value).unwrap();
        }
        symlink(fixture.sys.join("bus/usb"), replacement.join("subsystem")).unwrap();
        symlink(fixture.driver("usb"), replacement.join("driver")).unwrap();
        let moved = victim.with_file_name("2-4-old");
        let fired = Arc::new(AtomicUsize::new(0));
        let fired_hook = fired.clone();
        let victim_hook = victim.clone();
        let backend = fixture.backend().with_lookup_hook(Arc::new(move |path| {
            if path == victim_hook && fired_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                fs::rename(&victim_hook, &moved).unwrap();
                symlink(&replacement, &victim_hook).unwrap();
            }
        }));
        let devices = backend.inventory().unwrap();
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].busid.as_str(), "2-5");
    }

    #[test]
    fn foreign_export_and_missing_safety_data_are_not_eligible() {
        let fixture = Fixture::new();
        let foreign = fixture.device("3-1", "1111", "0001", 2);
        fs::remove_file(foreign.join("driver")).unwrap();
        symlink(fixture.driver("usbip-host"), foreign.join("driver")).unwrap();
        let unknown = fixture.device("3-2", "2222", "0002", 3);
        fs::remove_file(unknown.join("bDeviceClass")).unwrap();
        fs::remove_file(unknown.join("driver")).unwrap();
        let devices = fixture.backend().inventory().unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].safety, Safety::ForeignExport);
        assert!(matches!(devices[1].safety, Safety::Unknown(_)));
        assert!(!devices[0].attachable());
        assert!(!devices[1].attachable());
    }

    #[test]
    fn uncertain_boot_lists_but_forbids_reuse() {
        let fixture = Fixture::new();
        fixture.device("4-1", "3333", "0003", 4);
        let backend = crate::linux::LinuxSysfs::with_roots(
            &fixture.bus,
            &fixture.devices,
            &fixture.sys,
            BootIdentityValue::Uncertain,
        );
        let device = backend.inventory().unwrap().remove(0);
        assert!(matches!(
            device.incarnation.boot,
            BootIdentityValue::Uncertain
        ));
        assert!(!device.attachable());
    }
}

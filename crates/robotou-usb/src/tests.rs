use crate::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};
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

fn hello_frame() -> HelperFrame {
    HelperFrame::Control(Box::new(ControlFrame::Hello(Hello {
        protocol: HELPER_PROTOCOL,
        role: HelperRole::Export,
        session_id: SessionId::parse("0123456789abcdef0123456789abcdef").unwrap(),
        capabilities: HelperCapabilities::current(vec![HelperRole::Export]),
    })))
}

fn raw_control(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::new();
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.push(1);
    frame.extend_from_slice(payload);
    frame
}

fn operation_frame() -> HelperFrame {
    let owner = lease();
    HelperFrame::Control(Box::new(ControlFrame::Operation(Operation {
        session_id: SessionId::parse("0123456789abcdef0123456789abcdef").unwrap(),
        op: OpId {
            owner: owner.clone(),
            sequence: 1,
        },
        covers: GenerationCoverage {
            local: 0,
            remote: 0,
        },
        request: HelperRequest::PrepareExport {
            key: owner,
            profile: "profile".into(),
        },
    })))
}

fn failure_frame() -> HelperFrame {
    let owner = lease();
    HelperFrame::Control(Box::new(ControlFrame::Result(ResultEnvelope {
        session_id: SessionId::parse("0123456789abcdef0123456789abcdef").unwrap(),
        op: OpId { owner, sequence: 2 },
        covers: GenerationCoverage {
            local: 0,
            remote: 0,
        },
        reply: HelperReply::Failed(FailureDetail {
            error: UsbError::new(UsbErrorKind::Unavailable, "unavailable"),
            recovery_required: false,
        }),
    })))
}

fn control_payload(frame: &HelperFrame) -> Vec<u8> {
    FrameEncoder::encode(frame).unwrap()[5..].to_vec()
}

fn assert_control_payload_decodes(payload: &[u8]) {
    let frames = FrameDecoder::new().push(&raw_control(payload)).unwrap();
    assert_eq!(frames.len(), 1);
}

#[test]
fn codec_round_trips_arbitrary_chunk_splits_and_data_handles() {
    let frames = [
        hello_frame(),
        HelperFrame::Data {
            lease: LeaseHandle([7; 16]),
            bytes: (0..=255).collect(),
        },
    ];
    let encoded = frames
        .iter()
        .flat_map(|frame| FrameEncoder::encode(frame).unwrap())
        .collect::<Vec<_>>();
    for seed in 0..64_u64 {
        let mut decoder = FrameDecoder::new();
        let mut decoded = Vec::new();
        let mut offset = 0;
        let mut state = seed + 1;
        while offset < encoded.len() {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let width = 1 + ((state >> 32) as usize % 31);
            let end = (offset + width).min(encoded.len());
            decoded.extend(decoder.push(&encoded[offset..end]).unwrap());
            offset = end;
        }
        decoder.finish().unwrap();
        assert_eq!(decoded, frames);
    }
}

#[test]
fn codec_rejects_unknown_fields_at_every_control_record_layer() {
    for frame in [hello_frame(), operation_frame(), failure_frame()] {
        assert_control_payload_decodes(&control_payload(&frame));
    }

    let mut envelope: serde_json::Value =
        serde_json::from_slice(&control_payload(&hello_frame())).unwrap();
    envelope
        .as_object_mut()
        .unwrap()
        .insert("unknown".into(), serde_json::Value::Bool(true));

    let mut usb_id: serde_json::Value =
        serde_json::from_slice(&control_payload(&operation_frame())).unwrap();
    usb_id["message"]["request"]["key"]["incarnation"]["id"]
        .as_object_mut()
        .unwrap()
        .insert("unknown".into(), serde_json::Value::Bool(true));

    let mut failure_error: serde_json::Value =
        serde_json::from_slice(&control_payload(&failure_frame())).unwrap();
    failure_error["message"]["reply"]["error"]
        .as_object_mut()
        .unwrap()
        .insert("unknown".into(), serde_json::Value::Bool(true));

    for invalid in [envelope, usb_id, failure_error] {
        let payload = serde_json::to_vec(&invalid).unwrap();
        assert!(FrameDecoder::new().push(&raw_control(&payload)).is_err());
    }
}

#[test]
fn codec_duplicate_guard_rejects_otherwise_valid_envelope_and_nested_record() {
    let valid = String::from_utf8(control_payload(&hello_frame())).unwrap();
    assert_control_payload_decodes(valid.as_bytes());

    let duplicate_envelope = valid.replacen(
        "\"type\":\"hello\"",
        "\"type\":\"hello\",\"type\":\"hello\"",
        1,
    );
    let duplicate_nested = valid.replacen("\"protocol\":1", "\"protocol\":1,\"protocol\":1", 1);
    assert_ne!(duplicate_envelope, valid);
    assert_ne!(duplicate_nested, valid);
    assert!(FrameDecoder::new()
        .push(&raw_control(duplicate_envelope.as_bytes()))
        .is_err());
    assert!(FrameDecoder::new()
        .push(&raw_control(duplicate_nested.as_bytes()))
        .is_err());
}

#[test]
fn codec_rejects_truncation_oversize_invalid_tags_duplicates_unknowns_and_trailing_json() {
    let encoded = FrameEncoder::encode(&hello_frame()).unwrap();
    for end in 1..encoded.len() {
        let mut decoder = FrameDecoder::new();
        let _ = decoder.push(&encoded[..end]);
        assert!(decoder.finish().is_err(), "accepted truncation at {end}");
    }

    let mut oversized = Vec::from(((MAX_CONTROL_FRAME + 1) as u32).to_be_bytes());
    oversized.push(1);
    assert!(FrameDecoder::new().push(&oversized).is_err());
    crate::codec::reset_payload_allocation_count();
    assert!(read_helper_frame(&mut std::io::Cursor::new(&oversized)).is_err());
    assert_eq!(
        crate::codec::payload_allocation_count(),
        0,
        "oversized declarations must be rejected before payload allocation"
    );
    let mut invalid_kind = vec![0, 0, 0, 0, 99];
    assert!(FrameDecoder::new().push(&invalid_kind).is_err());
    invalid_kind.clear();

    for payload in [
        br#"{"type":"bogus","message":{}}"#.as_slice(),
        br#"{"type":"hello","type":"hello","message":{}}"#.as_slice(),
        br#"{"type":"hello","message":{"protocol":1,"role":"export","session_id":"0123456789abcdef0123456789abcdef","capabilities":{"protocol":1,"os":"linux","roles":[],"sudo_available":false,"usbip_available":false,"modprobe_available":false,"max_leases":16,"max_control_frame":4096,"max_data_frame":65536},"unknown":true}}"#.as_slice(),
        br#"{"type":"hello","message":{"protocol":1,"role":"export","session_id":"0123456789abcdef0123456789abcdef","capabilities":{"protocol":1,"os":"linux","roles":[],"sudo_available":false,"usbip_available":false,"modprobe_available":false,"max_leases":16,"max_control_frame":4096,"max_data_frame":65536}}}x"#.as_slice(),
    ] {
        assert!(FrameDecoder::new().push(&raw_control(payload)).is_err());
    }
}

#[test]
fn codec_deterministic_fuzz_inputs_never_escape_bounds_or_panic() {
    for seed in 0..2_000_u64 {
        let mut state = seed ^ 0xa5a5_5a5a_1234_5678;
        let length = (seed as usize % 96) + 1;
        let mut bytes = Vec::with_capacity(length);
        for _ in 0..length {
            state = state
                .wrapping_mul(2862933555777941757)
                .wrapping_add(3037000493);
            bytes.push((state >> 24) as u8);
        }
        let mut decoder = FrameDecoder::new();
        let result = decoder.push(&bytes);
        if result.is_ok() {
            let _ = decoder.finish();
        }
    }
}

#[test]
fn helper_internal_grammar_is_exact_and_reserved_malformed_argv_is_consumed() {
    let strings = |values: &[&str]| {
        values
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        parse_internal_request(&strings(&["__usb-probe"])),
        Some(Ok(InternalRequest::Probe))
    );
    assert!(matches!(
        parse_internal_request(&strings(&[
            "__usb-helper",
            "recover",
            "--lease",
            "0123456789abcdef0123456789abcdef"
        ])),
        Some(Ok(InternalRequest::RecoverLease(_)))
    ));
    for malformed in [
        strings(&["__usb-probe", "extra"]),
        strings(&["__usb-helper"]),
        strings(&["__usb-helper", "recover", "--lease", "ABC"]),
        strings(&["__usb-unknown"]),
    ] {
        assert!(matches!(parse_internal_request(&malformed), Some(Err(_))));
    }
    assert_eq!(parse_internal_request(&strings(&["normal"])), None);
    #[cfg(target_os = "linux")]
    assert!(matches!(
        dispatch_internal(&strings(&["__usb-probe"])),
        Some(Ok(HelperReply::Capabilities(_)))
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn privileged_internal_stubs_require_root_before_reporting_unsupported() {
    let strings = |values: &[&str]| {
        values
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>()
    };
    let commands = [
        strings(&["__usb-helper", "export"]),
        strings(&["__usb-helper", "import"]),
        strings(&["__usb-helper", "recover", "--inspect"]),
        strings(&[
            "__usb-helper",
            "recover",
            "--lease",
            "0123456789abcdef0123456789abcdef",
        ]),
    ];
    // SAFETY: geteuid has no preconditions and no side effects.
    let expected = if unsafe { libc::geteuid() } == 0 {
        UsbErrorKind::Unsupported
    } else {
        UsbErrorKind::SudoRequired
    };
    for command in commands {
        let error = dispatch_internal(&command).unwrap().unwrap_err();
        assert_eq!(error.kind, expected);
    }
}

#[cfg(not(target_os = "linux"))]
#[test]
fn internal_probe_and_privileged_stubs_are_unsupported_off_linux() {
    for command in [
        vec!["__usb-probe".to_owned()],
        vec!["__usb-helper".to_owned(), "export".to_owned()],
    ] {
        assert_eq!(
            dispatch_internal(&command).unwrap().unwrap_err().kind,
            UsbErrorKind::Unsupported
        );
    }
}

#[test]
fn request_ledger_replays_identical_results_and_rejects_id_reuse() {
    let key = lease();
    let operation = Operation {
        session_id: SessionId::parse("0123456789abcdef0123456789abcdef").unwrap(),
        op: OpId {
            owner: key.clone(),
            sequence: 44,
        },
        covers: GenerationCoverage {
            local: 2,
            remote: 3,
        },
        request: HelperRequest::PrepareExport {
            key,
            profile: "profile".into(),
        },
    };
    let mut ledger = RequestLedger::default();
    assert_eq!(ledger.admit(&operation), LedgerDecision::Execute);
    assert_eq!(ledger.admit(&operation), LedgerDecision::Pending);
    assert!(request_allowed(
        HelperRole::Export,
        HelperPhase::Admitted,
        &operation.request
    ));
    assert!(!request_allowed(
        HelperRole::Import,
        HelperPhase::Admitted,
        &operation.request
    ));
    let result = ResultEnvelope {
        session_id: operation.session_id.clone(),
        op: operation.op.clone(),
        covers: operation.covers,
        reply: HelperReply::Failed(FailureDetail {
            error: error(UsbErrorKind::Unavailable),
            recovery_required: false,
        }),
    };
    ledger.complete(result.clone()).unwrap();
    assert_eq!(
        ledger.admit(&operation),
        LedgerDecision::Replay(Box::new(result))
    );
    let mut changed = operation;
    changed.request = HelperRequest::BindOwned {
        lease: LeaseHandle([1; 16]),
    };
    assert_eq!(ledger.admit(&changed), LedgerDecision::ProtocolViolation);
}

#[test]
fn strict_backend_fakes_refuse_unscripted_root_work() {
    let clock = VirtualClock::default();
    let mut broker = SudoBroker::new(clock);
    let operation = OpId {
        owner: lease(),
        sequence: 99,
    };
    let challenge = broker.challenge(
        CredentialScope::Local {
            effective_user: "test".into(),
        },
        operation,
    );
    assert!(StrictFakeHelperSpawner
        .spawn(challenge.ticket(), HelperRole::Export)
        .is_err());
    let journal = JournalId::parse("0123456789abcdef0123456789abcdef").unwrap();
    assert!(StrictFakeJournalStore.read(&journal).is_err());
    assert!(StrictFakeLeaseLocks.acquire_export().is_err());
    assert!(StrictFakeSafetyProbe.check(&lease()).is_err());
    assert!(StrictFakeSocketFactory
        .connected_ipv4_pair(LOOPBACK_ANY_PORT)
        .is_err());
    let key = lease();
    let request = KernelRequest {
        lease: LeaseHandle([0; 16]),
        op: OpId {
            owner: key.clone(),
            sequence: 100,
        },
        key,
        covers: GenerationCoverage {
            local: 1,
            remote: 1,
        },
    };
    assert!(StrictFakeUsbKernel.bind_owned(&request).is_err());
}

#[test]
fn kernel_request_requires_full_owner_kind_and_issue_time_coverage() {
    let key = lease();
    let request = KernelRequest {
        lease: LeaseHandle([7; 16]),
        op: OpId {
            owner: key.clone(),
            sequence: 44,
        },
        key: key.clone(),
        covers: GenerationCoverage {
            local: 8,
            remote: 9,
        },
    };
    let admitted = OperationAdmission {
        op: request.op.clone(),
        record: OperationRecord {
            kind: EffectKind::Bind,
            covers_generation: request.covers,
            abandoned: false,
            late_result_recorded: false,
        },
    };
    request.validate_bind(&admitted).unwrap();
    assert!(request.validate_restore(&admitted).is_err());

    let mut wrong_coverage = admitted.clone();
    wrong_coverage.record.covers_generation.local += 1;
    assert!(request.validate_bind(&wrong_coverage).is_err());
    let mut abandoned = admitted.clone();
    abandoned.record.abandoned = true;
    assert!(request.validate_bind(&abandoned).is_err());

    let mut wrong_sequence = admitted.clone();
    wrong_sequence.op.sequence += 1;
    assert!(request.validate_bind(&wrong_sequence).is_err());
    let mut wrong_admitted_owner = admitted.clone();
    wrong_admitted_owner.op.owner.generation += 1;
    assert!(request.validate_bind(&wrong_admitted_owner).is_err());

    let mut inconsistent_request_owner = request.clone();
    inconsistent_request_owner.op.owner.generation += 1;
    assert!(inconsistent_request_owner.validate_bind(&admitted).is_err());
}

#[test]
fn full_identity_projection_distinguishes_every_incarnation_field() {
    let owner = lease();
    let base = full_identity(&owner);
    let mut variants = Vec::new();
    macro_rules! changed {
        ($field:ident, $value:expr) => {{
            let mut value = owner.clone();
            value.incarnation.$field = $value;
            variants.push(full_identity(&value));
        }};
    }
    changed!(boot, BootIdentityValue::Known("other-boot".into()));
    changed!(topology_path, "other/topology".into());
    changed!(busid, BusId::parse("2-9").unwrap());
    changed!(busnum, 2);
    changed!(devnum, 9);
    changed!(id, UsbId::parse("1234:5678").unwrap());
    changed!(serial, Some(b"other".to_vec()));
    changed!(serial_truncated, true);
    let mut bcd = owner.clone();
    bcd.incarnation.descriptors.bcd_device ^= 1;
    variants.push(full_identity(&bcd));
    let mut class = owner.clone();
    class.incarnation.descriptors.device_class = 0xff;
    variants.push(full_identity(&class));
    let mut configurations = owner.clone();
    configurations.incarnation.descriptors.configuration_count = 2;
    variants.push(full_identity(&configurations));
    let mut object_device = owner.clone();
    object_device.incarnation.kernel_object.device += 1;
    variants.push(full_identity(&object_device));
    let mut object_inode = owner.clone();
    object_inode.incarnation.kernel_object.inode += 1;
    variants.push(full_identity(&object_inode));

    for variant in variants {
        assert_ne!(base, variant);
    }

    let mut different_account = owner.clone();
    different_account.instance = "different-instance".into();
    assert_eq!(base, full_identity(&different_account));
    assert_ne!(account_token(&owner), account_token(&different_account));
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
    serial_truncated: bool,
    bcd_device: u16,
    device_class: u8,
    configuration_count: u8,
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
        serial_truncated: incarnation.serial_truncated,
        bcd_device: incarnation.descriptors.bcd_device,
        device_class: incarnation.descriptors.device_class,
        configuration_count: incarnation.descriptors.configuration_count,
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
    issuer: OpId,
    emitted_kind: EffectKind,
    issue_coverage: GenerationCoverage,
    scope: BTreeSet<FullIdentity>,
    kind: EvidenceKind,
    observed_generation: u64,
    successful: bool,
    delivered: bool,
    authoritative: bool,
}

#[derive(Debug, Clone)]
struct Work {
    op: OpId,
    kind: EffectKind,
    issue_coverage: GenerationCoverage,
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
    abandoned: HashSet<OpId>,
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
        serial_truncated: false,
        bcd_device: kind as u16,
        device_class: kind as u8,
        configuration_count: 1,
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
            abandoned: HashSet::new(),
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
                        issue_coverage: GenerationCoverage {
                            local: world.local_generation,
                            remote: world.remote_generation,
                        },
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
            issuer: work.op.clone(),
            emitted_kind: work.kind.clone(),
            issue_coverage: work.issue_coverage,
            scope: work.scope.clone(),
            kind: EvidenceKind::Local,
            observed_generation: world.local_generation,
            successful: successful_evidence(&event),
            delivered: false,
            authoritative: false,
        }),
        EffectKind::DetachRemote { .. } | EffectKind::ReconcileRemote => Some(CleanupEvidence {
            issuer: work.op.clone(),
            emitted_kind: work.kind.clone(),
            issue_coverage: work.issue_coverage,
            scope: work.scope.clone(),
            kind: EvidenceKind::Remote,
            observed_generation: world.remote_generation,
            successful: successful_evidence(&event),
            delivered: false,
            authoritative: false,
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
        let expected_class = match kind {
            EvidenceKind::Local => matches!(
                evidence.emitted_kind,
                EffectKind::RestoreLocal | EffectKind::Recover
            ),
            EvidenceKind::Remote => matches!(
                evidence.emitted_kind,
                EffectKind::DetachRemote { .. } | EffectKind::ReconcileRemote
            ),
        };
        let issued_generation = match kind {
            EvidenceKind::Local => evidence.issue_coverage.local,
            EvidenceKind::Remote => evidence.issue_coverage.remote,
        };
        evidence.kind == kind
            && expected_class
            && evidence.successful
            && evidence.delivered
            && evidence.authoritative
            && world.emitted.contains(&evidence.issuer.sequence)
            && !world.abandoned.contains(&evidence.issuer)
            && world
                .work
                .get(&evidence.issuer.sequence)
                .is_some_and(|work| {
                    work.op == evidence.issuer
                        && work.kind == evidence.emitted_kind
                        && work.scope == evidence.scope
                })
            && issued_generation >= generation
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
        let authoritative = result_op_for_test(&event).is_some_and(|event_op| {
            event_op == &work.op
                && world.emitted.contains(&sequence)
                && !world.abandoned.contains(&work.op)
                && before.outstanding.get(event_op).is_some_and(|record| {
                    !record.abandoned
                        && matching_result_for_test(&event, &record.kind)
                        && record.kind == work.kind
                })
        });
        world.work.get_mut(&sequence).unwrap().delivered = true;
        if let Some(evidence) = world.evidence.get_mut(&sequence) {
            evidence.delivered = true;
            evidence.authoritative = authoritative;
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
    // Deadline abandonment is world ground truth: the exact emitted, still-pending remote
    // operation and the deadline event establish it before the reducer is consulted. A timer
    // queued before delivery is stale once the world's result has been delivered.
    let deadline_op = match &event {
        Event::OperationDeadline { op, .. } => world.work.get(&op.sequence).and_then(|work| {
            (world.emitted.contains(&op.sequence)
                && work.op == *op
                && !work.delivered
                && matches!(
                    work.kind,
                    EffectKind::ConnectExport
                        | EffectKind::AttachRemote
                        | EffectKind::DetachRemote { .. }
                        | EffectKind::ReconcileRemote
                ))
            .then(|| op.clone())
        }),
        _ => None,
    };
    if let Some(op) = &deadline_op {
        world.abandoned.insert(op.clone());
    }

    let expected = expected_validity(lifecycle, &event);
    let reduction = reduce(lifecycle, event.clone());
    if reduction.is_ok() != expected {
        return Err(format!(
            "validity mismatch class={:?} expected={expected}: {event:?}",
            event_class(&event)
        ));
    }
    if let Ok((after, effects)) = reduction {
        if let Some(op) = &deadline_op {
            let reducer_abandoned = after
                .outstanding
                .get(op)
                .is_some_and(|record| record.abandoned);
            if !reducer_abandoned {
                return Err(format!(
                    "deadline abandonment disagreement for {op:?}: world=true reducer=false"
                ));
            }
        }
        *lifecycle = after;
        ingest_effects(world, effects);
    }
    world.action_log.push(format!("event {event:?}"));
    Ok(())
}

fn corrupted_clean_fixture() -> (Lifecycle, World, OpId) {
    let owner = lease_named("oracle", 901);
    let op = OpId {
        owner: owner.clone(),
        sequence: 901,
    };
    let mut lifecycle = Lifecycle::default();
    lifecycle.lease = Some(owner);
    lifecycle.state = UsbState::Detaching;
    lifecycle.prepared = PreparedObligation::Released;
    lifecycle.local = LocalObligation::NotBound;
    lifecycle.remote = RemoteObligation::Clean;
    let mut world = World::default();
    world.retired.insert(op.sequence);
    (lifecycle, world, op)
}

fn insert_oracle_evidence(
    world: &mut World,
    issuer: OpId,
    work_op: OpId,
    emitted_kind: EffectKind,
    emitted: bool,
) {
    let sequence = issuer.sequence;
    if emitted {
        world.emitted.insert(sequence);
    }
    world.work.insert(
        sequence,
        Work {
            op: work_op,
            kind: emitted_kind.clone(),
            issue_coverage: GenerationCoverage {
                local: 0,
                remote: 0,
            },
            scope: BTreeSet::new(),
            dispatched: true,
            frozen: None,
            delivered: true,
            blocked: false,
        },
    );
    world.evidence.insert(
        sequence,
        CleanupEvidence {
            issuer,
            emitted_kind,
            issue_coverage: GenerationCoverage {
                local: 0,
                remote: 0,
            },
            scope: BTreeSet::new(),
            kind: EvidenceKind::Remote,
            observed_generation: 0,
            successful: true,
            delivered: true,
            authoritative: true,
        },
    );
}

#[test]
fn cleanup_oracle_rejects_abandoned_unsolicited_wrong_class_and_replayed_evidence() {
    let (lifecycle, mut abandoned, op) = corrupted_clean_fixture();
    insert_oracle_evidence(
        &mut abandoned,
        op.clone(),
        op.clone(),
        EffectKind::ReconcileRemote,
        true,
    );
    abandoned.abandoned.insert(op.clone());
    assert!(check_world(&lifecycle, &abandoned).is_err());

    let (lifecycle, mut unsolicited, op) = corrupted_clean_fixture();
    insert_oracle_evidence(
        &mut unsolicited,
        op.clone(),
        op,
        EffectKind::ReconcileRemote,
        false,
    );
    assert!(check_world(&lifecycle, &unsolicited).is_err());

    let (lifecycle, mut wrong_class, op) = corrupted_clean_fixture();
    insert_oracle_evidence(
        &mut wrong_class,
        op.clone(),
        op,
        EffectKind::RestoreLocal,
        true,
    );
    assert!(check_world(&lifecycle, &wrong_class).is_err());

    let (lifecycle, mut replayed, op) = corrupted_clean_fixture();
    let mut other = op.clone();
    other.owner.instance = "replayed-owner".into();
    insert_oracle_evidence(&mut replayed, op, other, EffectKind::ReconcileRemote, true);
    assert!(check_world(&lifecycle, &replayed).is_err());

    let (lifecycle, mut stale, op) = corrupted_clean_fixture();
    insert_oracle_evidence(
        &mut stale,
        op.clone(),
        op,
        EffectKind::ReconcileRemote,
        true,
    );
    stale.remote_generation = 1;
    assert!(check_world(&lifecycle, &stale).is_err());
}

fn attached_simulator() -> (Lifecycle, World) {
    let mut lifecycle = Lifecycle::default();
    let mut world = World::default();
    attempt_event(
        &mut lifecycle,
        &mut world,
        Event::AttachRequested(lease_named("abandonment", 902)),
    )
    .unwrap();
    for (sequence, choice) in [(1, 0), (2, 1), (3, 1), (4, 1)] {
        run_work(&mut lifecycle, &mut world, sequence, choice).unwrap();
    }
    attempt_event(&mut lifecycle, &mut world, Event::DetachRequested).unwrap();
    run_work(&mut lifecycle, &mut world, 5, 1).unwrap();
    run_work(&mut lifecycle, &mut world, 6, 1).unwrap();
    (lifecycle, world)
}

#[test]
fn world_deadline_fact_detects_reducer_abandonment_disagreement() {
    let owner = lease_named("deadline-disagreement", 903);
    let op = OpId { owner, sequence: 1 };
    let mut lifecycle = Lifecycle::default();
    let mut world = World::default();
    world.emitted.insert(op.sequence);
    world.work.insert(
        op.sequence,
        Work {
            op: op.clone(),
            kind: EffectKind::ReconcileRemote,
            issue_coverage: GenerationCoverage {
                local: 0,
                remote: 0,
            },
            scope: BTreeSet::new(),
            dispatched: true,
            frozen: None,
            delivered: false,
            blocked: false,
        },
    );
    let result = attempt_event(
        &mut lifecycle,
        &mut world,
        Event::OperationDeadline {
            op: op.clone(),
            deadline: Duration::from_secs(5),
        },
    );
    assert!(result.is_err());
    assert!(world.abandoned.contains(&op));
}

#[test]
fn stale_deadlines_after_attach_and_detach_delivery_are_ignored() {
    let mut attach_lifecycle = Lifecycle::default();
    let mut attach_world = World::default();
    attempt_event(
        &mut attach_lifecycle,
        &mut attach_world,
        Event::AttachRequested(lease_named("stale-attach", 904)),
    )
    .unwrap();
    for (sequence, choice) in [(1, 0), (2, 1), (3, 1), (4, 1)] {
        run_work(&mut attach_lifecycle, &mut attach_world, sequence, choice).unwrap();
    }
    let attach = attach_world.work[&4].op.clone();
    attempt_event(
        &mut attach_lifecycle,
        &mut attach_world,
        Event::OperationDeadline {
            op: attach.clone(),
            deadline: Duration::from_secs(5),
        },
    )
    .unwrap();
    assert!(!attach_world.abandoned.contains(&attach));

    let (mut detach_lifecycle, mut detach_world) = attached_simulator();
    let detach = detach_world.work[&7].op.clone();
    dispatch(&mut detach_world, 7);
    execute(&mut detach_world, 7, 1);
    deliver(&mut detach_lifecycle, &mut detach_world, 7, false).unwrap();
    attempt_event(
        &mut detach_lifecycle,
        &mut detach_world,
        Event::OperationDeadline {
            op: detach.clone(),
            deadline: Duration::from_secs(5),
        },
    )
    .unwrap();
    assert!(!detach_world.abandoned.contains(&detach));
}

#[test]
fn real_detach_and_reconcile_deadlines_are_world_abandonment_facts() {
    let (mut detach_lifecycle, mut detach_world) = attached_simulator();
    let detach = detach_world.work.get(&7).unwrap().op.clone();
    dispatch(&mut detach_world, 7);
    execute(&mut detach_world, 7, 1);
    attempt_event(
        &mut detach_lifecycle,
        &mut detach_world,
        Event::OperationDeadline {
            op: detach.clone(),
            deadline: Duration::from_secs(5),
        },
    )
    .unwrap();
    assert!(detach_world.abandoned.contains(&detach));
    assert!(detach_lifecycle.outstanding[&detach].abandoned);
    deliver(&mut detach_lifecycle, &mut detach_world, 7, false).unwrap();
    assert!(!detach_world.evidence[&7].authoritative);

    let (mut reconcile_lifecycle, mut reconcile_world) = attached_simulator();
    let detach = reconcile_world.work.get(&7).unwrap().op.clone();
    dispatch(&mut reconcile_world, 7);
    execute(&mut reconcile_world, 7, 1);
    attempt_event(
        &mut reconcile_lifecycle,
        &mut reconcile_world,
        Event::OperationDeadline {
            op: detach,
            deadline: Duration::from_secs(5),
        },
    )
    .unwrap();
    let reconcile_sequence = reconcile_world
        .work
        .iter()
        .find_map(|(sequence, work)| {
            matches!(work.kind, EffectKind::ReconcileRemote).then_some(*sequence)
        })
        .unwrap();
    let reconcile = reconcile_world.work[&reconcile_sequence].op.clone();
    dispatch(&mut reconcile_world, reconcile_sequence);
    execute(&mut reconcile_world, reconcile_sequence, 1);
    attempt_event(
        &mut reconcile_lifecycle,
        &mut reconcile_world,
        Event::OperationDeadline {
            op: reconcile.clone(),
            deadline: Duration::from_secs(5),
        },
    )
    .unwrap();
    assert!(reconcile_world.abandoned.contains(&reconcile));
    assert!(reconcile_lifecycle.outstanding[&reconcile].abandoned);
    deliver(
        &mut reconcile_lifecycle,
        &mut reconcile_world,
        reconcile_sequence,
        false,
    )
    .unwrap();
    assert!(!reconcile_world.evidence[&reconcile_sequence].authoritative);
}

#[test]
fn duplicate_delivery_after_abandonment_does_not_authorize_evidence() {
    let (mut lifecycle, mut world) = attached_simulator();
    let detach = world.work.get(&7).unwrap().op.clone();
    dispatch(&mut world, 7);
    execute(&mut world, 7, 1);
    attempt_event(
        &mut lifecycle,
        &mut world,
        Event::OperationDeadline {
            op: detach,
            deadline: Duration::from_secs(5),
        },
    )
    .unwrap();
    deliver(&mut lifecycle, &mut world, 7, false).unwrap();
    assert!(!world.evidence[&7].authoritative);
    let mut corrupted_after_first = lifecycle.clone();
    corrupted_after_first.remote = RemoteObligation::Clean;
    let error = check_world(&corrupted_after_first, &world).unwrap_err();
    assert!(error.contains("early-evidence"), "{error}");

    deliver(&mut lifecycle, &mut world, 7, true).unwrap();
    assert!(!world.evidence[&7].authoritative);
    lifecycle.remote = RemoteObligation::Clean;
    let error = check_world(&lifecycle, &world).unwrap_err();
    assert!(error.contains("early-evidence"), "{error}");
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
            issue_coverage: GenerationCoverage {
                local: world.local_generation,
                remote: world.remote_generation,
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
fn strict_command_fake_never_invents_settlement_after_unsettled() {
    let runner = FakeCommandRunner::default();
    runner.push(Err(UsbError::new(UsbErrorKind::Unsettled, "scripted")));
    let mut running = runner
        .spawn(&SystemCommand {
            program: "/fixture/tool".into(),
            args: vec![],
            privilege: Privilege::User,
            timeout: Duration::from_secs(1),
            output_limit: 1,
        })
        .unwrap();
    assert_eq!(running.wait().unwrap_err().kind, UsbErrorKind::Unsettled);
    assert_eq!(running.settlement(), CommandSettlement::Unsettled);
    assert!(running.wait().is_err());
    assert_eq!(
        running.settlement(),
        CommandSettlement::Unsettled,
        "repeated wait upgraded Unsettled"
    );
    running.cancel().unwrap();
    assert_eq!(
        running.settlement(),
        CommandSettlement::Unsettled,
        "cancel upgraded Unsettled"
    );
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
    let mut running = runner.spawn(&spec).unwrap();
    let identity = running.identity().unwrap();
    assert!(identity.pid > 0 && identity.start_time_ticks > 0);
    assert_eq!(running.settlement(), CommandSettlement::Running);
    assert_eq!(running.wait().unwrap().status, 0);
    assert_eq!(running.identity(), Some(identity));
    assert_eq!(running.settlement(), CommandSettlement::ReapedAndDrained);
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
    mod export;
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
            let path = self.interface_unbound(busid, suffix, class);
            symlink(self.driver(driver), path.join("driver")).unwrap();
            path
        }

        fn interface_unbound(&self, busid: &str, suffix: &str, class: &str) -> PathBuf {
            let name = format!("{busid}:{suffix}");
            let path = self.devices.join("pci0000/usb1").join(busid).join(&name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("bInterfaceClass"), class).unwrap();
            symlink(self.sys.join("bus/usb"), path.join("subsystem")).unwrap();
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
    fn snapshot_captures_device_and_interface_bindings() {
        let fixture = Fixture::new();
        fixture.device("4-2", "3333", "0004", 5);
        fixture.interface("4-2", "1.0", "ff\n", "serial_driver");
        let snapshot = fixture
            .backend()
            .snapshot(&BusId::parse("4-2").unwrap())
            .unwrap();
        assert_eq!(snapshot.busid, Some(BusId::parse("4-2").unwrap()));
        assert_eq!(snapshot.device_driver.as_deref(), Some("usb"));
        assert_eq!(snapshot.interfaces.len(), 1);
        assert_eq!(
            snapshot.interfaces[0].driver.as_deref(),
            Some("serial_driver")
        );
    }

    #[test]
    fn snapshot_accepts_verified_unbound_bindings() {
        let fixture = Fixture::new();
        let device = fixture.device("4-7", "3333", "0007", 8);
        fs::remove_file(device.join("driver")).unwrap();
        fixture.interface_unbound("4-7", "1.0", "ff\n");
        let snapshot = fixture
            .backend()
            .snapshot(&BusId::parse("4-7").unwrap())
            .unwrap();
        assert_eq!(snapshot.device_driver, None);
        assert_eq!(snapshot.interfaces.len(), 1);
        assert_eq!(snapshot.interfaces[0].driver, None);
    }

    #[test]
    fn foreign_export_snapshot_rejects_incomplete_interface_inspection() {
        let fixture = Fixture::new();
        let device = fixture.device("4-8", "3333", "0008", 9);
        fs::remove_file(device.join("driver")).unwrap();
        symlink(fixture.driver("usbip-host"), device.join("driver")).unwrap();
        let interface = fixture.interface("4-8", "1.0", "ff\n", "broken_driver");
        let driver = fs::read_link(interface.join("driver")).unwrap();
        fs::remove_file(interface.join("driver")).unwrap();
        fs::remove_dir(driver).unwrap();
        symlink(
            fixture.sys.join("bus/usb/drivers/missing"),
            interface.join("driver"),
        )
        .unwrap();
        assert_eq!(
            fixture.backend().inventory().unwrap()[0].safety,
            Safety::ForeignExport
        );
        assert_eq!(
            fixture
                .backend()
                .snapshot(&BusId::parse("4-8").unwrap())
                .unwrap_err()
                .kind,
            UsbErrorKind::Unavailable
        );

        let fixture = Fixture::new();
        let device = fixture.device("4-9", "3333", "0009", 10);
        fs::remove_file(device.join("driver")).unwrap();
        symlink(fixture.driver("usbip-host"), device.join("driver")).unwrap();
        fixture.interface("4-9", "1.0", "ff\n", "serial_driver");
        fs::remove_file(fixture.bus.join("4-9:1.0")).unwrap();
        symlink(
            fixture.devices.join("pci0000/usb1/4-9"),
            fixture.bus.join("4-9:1.0"),
        )
        .unwrap();
        assert_eq!(
            fixture.backend().inventory().unwrap()[0].safety,
            Safety::ForeignExport
        );
        assert_eq!(
            fixture
                .backend()
                .snapshot(&BusId::parse("4-9").unwrap())
                .unwrap_err()
                .kind,
            UsbErrorKind::Unavailable
        );
    }

    #[test]
    fn snapshot_rejects_replacement_between_revalidation_and_binding_read() {
        let fixture = Fixture::new();
        let original = fixture.device("4-5", "3333", "0005", 11);
        let replacement = fixture.device("4-6", "3333", "0006", 12);
        fs::remove_file(fixture.bus.join("4-6")).unwrap();
        let original_vendor = original.join("idVendor");
        let bus_entry = fixture.bus.join("4-5");
        let count = Arc::new(AtomicUsize::new(0));
        let hook_count = count.clone();
        let backend = fixture.backend().with_read_hook(Arc::new(move |path| {
            if path == original_vendor && hook_count.fetch_add(1, Ordering::SeqCst) == 2 {
                fs::remove_file(&bus_entry).unwrap();
                symlink(&replacement, &bus_entry).unwrap();
            }
        }));
        let error = backend.snapshot(&BusId::parse("4-5").unwrap()).unwrap_err();
        assert!(matches!(
            error.kind,
            UsbErrorKind::IncarnationChanged | UsbErrorKind::DeviceGone
        ));
    }

    #[test]
    fn snapshot_enforces_interface_maximum_without_truncation() {
        let fixture = Fixture::new();
        fixture.device("5-1", "3333", "0010", 13);
        for index in 0..MAX_INTERFACES_PER_DEVICE {
            fixture.interface("5-1", &format!("1.{index}"), "ff\n", "serial_driver");
        }
        let exact = fixture
            .backend()
            .snapshot(&BusId::parse("5-1").unwrap())
            .unwrap();
        assert_eq!(exact.interfaces.len(), MAX_INTERFACES_PER_DEVICE);

        fixture.interface("5-1", "2.0", "ff\n", "serial_driver");
        assert_eq!(
            fixture
                .backend()
                .snapshot(&BusId::parse("5-1").unwrap())
                .unwrap_err()
                .kind,
            UsbErrorKind::Unavailable
        );
    }

    #[test]
    fn pinned_revalidation_rejects_descriptor_change_and_same_busid_replacement() {
        let fixture = Fixture::new();
        let original = fixture.device("4-3", "3333", "0005", 6);
        let backend = fixture.backend();
        let busid = BusId::parse("4-3").unwrap();
        let pinned = backend.pin_device(&busid).unwrap();
        fs::write(original.join("bcdDevice"), "0101\n").unwrap();
        assert_eq!(
            backend.revalidate_incarnation(&pinned).unwrap_err().kind,
            UsbErrorKind::IncarnationChanged
        );

        fs::write(original.join("bcdDevice"), "0100\n").unwrap();
        let pinned = backend.pin_device(&busid).unwrap();
        let moved = original.with_file_name("4-3-old");
        fs::rename(&original, &moved).unwrap();
        fs::remove_file(fixture.bus.join("4-3")).unwrap();
        fixture.device("4-3", "3333", "0005", 6);
        assert_eq!(
            backend.revalidate_incarnation(&pinned).unwrap_err().kind,
            UsbErrorKind::IncarnationChanged
        );
    }

    #[test]
    fn unknown_boot_snapshot_is_read_only_but_incarnation_is_not_reusable() {
        let fixture = Fixture::new();
        fixture.device("4-4", "3333", "0006", 7);
        let backend = crate::linux::LinuxSysfs::with_roots(
            &fixture.bus,
            &fixture.devices,
            &fixture.sys,
            BootIdentityValue::Uncertain,
        );
        let busid = BusId::parse("4-4").unwrap();
        let pinned = backend.pin_device(&busid).unwrap();
        let incarnation = backend.revalidate_incarnation(&pinned).unwrap();
        assert!(!incarnation.reusable());
        assert_eq!(backend.snapshot(&busid).unwrap().busid, Some(busid));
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

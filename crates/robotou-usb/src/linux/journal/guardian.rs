//! Local, single-device guardian. The privileged entry point stays disabled until
//! the kernel implementation can independently prove ownership of every binding.
use super::*;
use crate::{
    Clock, ControlFrame, DeviceIncarnation, FrameDecoder, HelperFrame, KernelRequest, LeaseHandle,
    RestorationDisposition, SafetyProbe, UsbKernel,
};
use std::os::unix::net::UnixStream;
use std::time::Duration;

const EXPIRY: Duration = Duration::from_secs(5);

/// A complete local snapshot requires both export and match entries absent.
/// Owned requires independent evidence of both entries and a pinned incarnation.
/// Implementations must return an error on partial or ambiguous observations.
#[derive(Debug, PartialEq, Eq)]
pub enum Binding {
    Local {
        device: DeviceIncarnation,
        configuration: u8,
        drivers: DriverSnapshot,
    },
    Owned {
        owner: LeaseKey,
        lease: LeaseHandle,
    },
}

pub trait GuardedDrivers: UsbKernel + SafetyProbe {
    fn observe(&self, bus: &crate::BusId) -> Result<Binding, UsbError>;
    /// Fence only this owner's endpoints and prove all mutations have settled.
    fn settle(&self, owner: &LeaseKey) -> Result<(), UsbError>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Stop,
    Expired,
    ControlLost,
    InvalidControl,
}

fn unproven() -> UsbError {
    UsbError::new(
        UsbErrorKind::RecoveryRequired,
        "cannot verify local USB ownership or restoration",
    )
}

fn verify_snapshot(j: &LeaseJournal) -> Result<(), UsbError> {
    j.validate()?;
    let drivers = &j.original_drivers;
    let bus = j.key.incarnation.busid.as_str();
    let mut targets = vec![DriverTargetEvidence {
        target: bus.into(),
        driver: drivers.device_driver.clone(),
    }];
    let mut names = Vec::new();
    let prefix = format!("{bus}:{}.", j.configuration_value);
    for interface in &drivers.interfaces {
        let number = interface
            .interface
            .strip_prefix(&prefix)
            .and_then(|s| s.parse::<u8>().ok())
            .ok_or_else(unproven)?;
        if format!("{prefix}{number}") != interface.interface
            || names.contains(&interface.interface)
        {
            return Err(unproven());
        }
        names.push(interface.interface.clone());
        targets.push(DriverTargetEvidence {
            target: interface.interface.clone(),
            driver: interface.driver.clone(),
        });
    }
    if !j.export_entry_absent
        || !j.match_entry_absent
        || !j.key.incarnation.reusable()
        || names != j.interface_set
        || targets != j.driver_targets
        || j.configuration_value == 0
        || j.command_worker.is_some()
        || j.connected_socket.is_some()
        || matches!(
            j.phase,
            JournalPhase::SocketIntent | JournalPhase::Exporting | JournalPhase::ReleaseIntent
        )
    {
        return Err(unproven());
    }
    Ok(())
}

fn local(j: &LeaseJournal) -> Binding {
    Binding::Local {
        device: j.key.incarnation.clone(),
        configuration: j.configuration_value,
        drivers: j.original_drivers.clone(),
    }
}

/// The durable intent determines the exact request. An observation alone
/// cannot make a receipt for another operation or lease valid.
fn pending_request(j: &LeaseJournal, lease: LeaseHandle) -> Result<KernelRequest, UsbError> {
    let pending = j.pending_operation.as_ref().ok_or_else(unproven)?;
    let request = KernelRequest {
        lease,
        key: j.key.clone(),
        op: pending.op.clone(),
        covers: pending.covers,
    };
    request.validate_owner()?;
    Ok(request)
}

fn mark_uncertain(store: &RootJournalStore, j: &mut LeaseJournal) -> UsbError {
    // If writing the observation fails, leave the durable intent for recovery.
    if j.pending_operation.is_some() {
        let _ = store.commit_observation(j, JournalPhase::RecoveryRequired);
    } else {
        let _ = store.update_phase(j, JournalPhase::RecoveryRequired);
    }
    unproven()
}

fn restore(
    store: &RootJournalStore,
    drivers: &dyn GuardedDrivers,
    j: &mut LeaseJournal,
    expected: Option<LeaseHandle>,
) -> Result<(), UsbError> {
    drivers
        .settle(&j.key)
        .map_err(|_| mark_uncertain(store, j))?;
    let locks = RootLeaseLocks::from_tree(store.tree.clone());
    let _lane = locks
        .acquire_mutation_typed()
        .map_err(|_| mark_uncertain(store, j))?;
    let state = drivers
        .observe(&j.key.incarnation.busid)
        .map_err(|_| mark_uncertain(store, j))?;
    if state == local(j) {
        return store.remove(&j.journal_id);
    }
    let Binding::Owned { owner, lease } = state else {
        return Err(mark_uncertain(store, j));
    };
    if owner != j.key
        || expected.is_some_and(|handle| handle != lease)
        || !j.phase.possible_mutation()
        || (j.pending_operation.is_none() && j.last_observed_operation.is_none())
    {
        return Err(mark_uncertain(store, j));
    }
    let mut op = j
        .pending_operation
        .as_ref()
        .or(j.last_observed_operation.as_ref())
        .cloned()
        .ok_or_else(unproven)?;
    op.op.sequence = op.op.sequence.checked_add(1).ok_or_else(unproven)?;
    j.owned_export = OwnedExportEvidence {
        match_entry_added: true,
        export_binding_owned: true,
    };
    store.write_intent(j, JournalPhase::RestoreIntent, op)?;
    let request = pending_request(j, lease)?;
    let verified = drivers.restore_owned(&request).is_ok_and(|receipt| {
        receipt.request() == &request
            && receipt.journal() == &j.journal_id
            && receipt.disposition() == RestorationDisposition::ExactBindings
    });
    if !verified || drivers.observe(&j.key.incarnation.busid).ok() != Some(local(j)) {
        return Err(mark_uncertain(store, j));
    }
    j.owned_export = OwnedExportEvidence {
        match_entry_added: false,
        export_binding_owned: false,
    };
    store.commit_observation(j, JournalPhase::LocallyRestored)?;
    store.remove(&j.journal_id)
}

/// Recovery retains the same-boot, same-caller device lock until final verification.
pub fn recover_one(
    store: &RootJournalStore,
    drivers: &dyn GuardedDrivers,
    id: &JournalId,
    boot: &str,
    uid: u32,
) -> Result<(), UsbError> {
    let locks = RootLeaseLocks::from_tree(store.tree.clone());
    let _export = locks.acquire_export_typed()?;
    let mut verified = store.authorize_recovery(id, boot, uid, false)?;
    verify_snapshot(&verified.journal)?;
    restore(store, drivers, &mut verified.journal, None)
}

/// Run on the dedicated guardian thread with a private control stream. No data
/// forwarding, blocking SSH writes or UI work may share this deadline.
pub fn supervise(
    store: &RootJournalStore,
    drivers: &dyn GuardedDrivers,
    mut j: LeaseJournal,
    lease: LeaseHandle,
    operation: JournalOperation,
    clock: &dyn Clock,
    mut control: UnixStream,
) -> Result<End, UsbError> {
    verify_snapshot(&j)?;
    if j.phase != JournalPhase::Prepared
        || j.last_observed_operation.is_some()
        || j.owned_export.match_entry_added
        || j.owned_export.export_binding_owned
        || operation.op.owner != j.key
        || operation.op.sequence == u64::MAX
    {
        return Err(unproven());
    }
    let locks = RootLeaseLocks::from_tree(store.tree.clone());
    let _export = locks.acquire_export_typed()?;
    if !store
        .inspect_recovery(&j.boot_id, j.initiating_uid)?
        .is_empty()
    {
        return Err(unproven());
    }
    let _device = locks.acquire_device_typed(&j.key.incarnation.busid)?;
    let deadline = clock.now().saturating_add(EXPIRY);
    let bound = {
        let _lane = locks.acquire_mutation_typed()?;
        drivers.check(&j.key)?;
        if drivers.observe(&j.key.incarnation.busid)? != local(&j) {
            return Err(unproven());
        }
        store.create_record(&j)?;
        store.write_intent(&mut j, JournalPhase::BindIntent, operation)?;
        let request = pending_request(&j, lease)?;
        drivers.bind_owned(&request).is_ok_and(|receipt| {
            receipt.request() == &request && receipt.journal() == &j.journal_id
        }) && drivers.observe(&j.key.incarnation.busid).ok()
            == Some(Binding::Owned {
                owner: j.key.clone(),
                lease,
            })
    };
    if !bound {
        restore(store, drivers, &mut j, Some(lease))?;
        return Err(UsbError::new(
            UsbErrorKind::Bind,
            "USB binding was not verified",
        ));
    }
    j.owned_export = OwnedExportEvidence {
        match_entry_added: true,
        export_binding_owned: true,
    };
    if let Err(error) = store.commit_observation(&mut j, JournalPhase::Bound) {
        restore(store, drivers, &mut j, Some(lease))?;
        return Err(error);
    }
    let end = monitor(&mut control, clock, deadline, lease, &mut j);
    drop(control);
    restore(store, drivers, &mut j, Some(lease))?;
    Ok(end)
}

fn monitor(
    control: &mut UnixStream,
    clock: &dyn Clock,
    mut deadline: Duration,
    lease: LeaseHandle,
    j: &mut LeaseJournal,
) -> End {
    let mut decoder = FrameDecoder::new();
    let mut buf = [0; 4096];
    loop {
        let left = deadline.saturating_sub(clock.now());
        if left.is_zero() {
            return End::Expired;
        }
        if control
            .set_read_timeout(Some(left.min(Duration::from_millis(50))))
            .is_err()
        {
            return End::ControlLost;
        }
        let len = match control.read(&mut buf) {
            Ok(0) => return End::ControlLost,
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            Err(_) => return End::ControlLost,
        };
        let Ok(frames) = decoder.push(&buf[..len]) else {
            return End::InvalidControl;
        };
        for frame in frames {
            let now = clock.now();
            if now >= deadline {
                return End::Expired;
            }
            let HelperFrame::Control(body) = frame else {
                return End::InvalidControl;
            };
            let (session, handle, key, counter, stop) = match *body {
                ControlFrame::Renew(r) => (r.session_id, r.lease, r.key, r.counter, false),
                ControlFrame::StopLease(r) => (r.session_id, r.lease, r.key, r.counter, true),
                _ => return End::InvalidControl,
            };
            if session != j.session_id
                || handle != lease
                || key != j.key
                || counter <= j.heartbeat_counter
            {
                return End::InvalidControl;
            }
            if stop {
                return End::Stop;
            }
            j.heartbeat_counter = counter;
            deadline = now.saturating_add(EXPIRY);
        }
    }
}

use super::*;
use crate::{
    write_helper_frame, BindReceipt, ControlFrame, HelperFrame, InterfaceDriver, KernelRequest,
    LeaseHandle, Renew, RestorationDisposition, RestorationReceipt, SafetyProbe, StopLease,
    UsbKernel, VirtualClock,
};
use guardian::{recover_one, supervise, Binding, End, GuardedDrivers};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const HANDLE: LeaseHandle = LeaseHandle([3; 16]);

fn prepared() -> LeaseJournal {
    let mut j = record("abababababababababababababababab", JournalPhase::Prepared);
    j.original_drivers.interfaces.push(InterfaceDriver {
        interface: j.interface_set[0].clone(),
        class: Some(0xff),
        driver: Some("serial".into()),
    });
    j.driver_targets.push(DriverTargetEvidence {
        target: j.interface_set[0].clone(),
        driver: Some("serial".into()),
    });
    j
}

struct Device<'a> {
    store: &'a RootJournalStore,
    j: LeaseJournal,
    state: Mutex<Binding>,
    restores: AtomicUsize,
    clock: VirtualClock,
    stale_bind: bool,
    stale_restore: bool,
    fail_restore: bool,
    replace: bool,
    unsettled: bool,
    expire: bool,
}

impl<'a> Device<'a> {
    fn new(store: &'a RootJournalStore) -> Self {
        let j = prepared();
        let state = Mutex::new(Binding::Local {
            device: j.key.incarnation.clone(),
            configuration: 1,
            drivers: j.original_drivers.clone(),
        });
        Self {
            store,
            j,
            state,
            restores: AtomicUsize::new(0),
            clock: VirtualClock::default(),
            stale_bind: false,
            stale_restore: false,
            fail_restore: false,
            replace: false,
            unsettled: false,
            expire: false,
        }
    }
    fn run(&self, stream: UnixStream) -> Result<End, UsbError> {
        supervise(
            self.store,
            self,
            self.j.clone(),
            HANDLE,
            journal_operation(&self.j),
            &self.clock,
            stream,
        )
    }
    fn phase(&self) -> JournalPhase {
        self.store.read_record(&self.j.journal_id).unwrap().phase
    }
    fn recover(&self) -> Result<(), UsbError> {
        recover_one(self.store, self, &self.j.journal_id, "boot-a", uid())
    }
}

impl SafetyProbe for Device<'_> {
    fn check(&self, key: &LeaseKey) -> Result<(), UsbError> {
        assert_eq!(key, &self.j.key);
        Ok(())
    }
}

impl UsbKernel for Device<'_> {
    fn bind_owned(&self, request: &KernelRequest) -> Result<BindReceipt, UsbError> {
        assert_eq!(self.phase(), JournalPhase::BindIntent);
        assert!(self.recover().is_err());
        assert_eq!(request.key, self.j.key);
        assert_eq!(request.lease, HANDLE);
        assert_eq!(request.op, journal_operation(&self.j).op);
        assert_eq!(request.covers, journal_operation(&self.j).covers);
        *self.state.lock().unwrap() = Binding::Owned {
            owner: request.key.clone(),
            lease: request.lease,
        };
        if self.expire {
            self.clock.advance(Duration::from_secs(5));
        }
        let mut reply = request.clone();
        if self.stale_bind {
            reply.op.sequence -= 1;
        }
        Ok(BindReceipt::new(reply, self.j.journal_id.clone()))
    }

    fn restore_owned(&self, request: &KernelRequest) -> Result<RestorationReceipt, UsbError> {
        assert_eq!(self.phase(), JournalPhase::RestoreIntent);
        assert_eq!(request.lease, HANDLE);
        assert_eq!(request.key, self.j.key);
        let record = self.store.read_record(&self.j.journal_id).unwrap();
        let intent = record.pending_operation.unwrap();
        assert_eq!(request.op, intent.op);
        assert_eq!(request.covers, intent.covers);
        assert_eq!(record.original_drivers, self.j.original_drivers);
        self.restores.fetch_add(1, Ordering::SeqCst);
        if !self.fail_restore {
            *self.state.lock().unwrap() = Binding::Local {
                device: request.key.incarnation.clone(),
                configuration: 1,
                drivers: record.original_drivers,
            };
        }
        let mut reply = request.clone();
        if self.stale_restore {
            reply.covers.local ^= 1;
        }
        Ok(RestorationReceipt::new(
            reply,
            self.j.journal_id.clone(),
            RestorationDisposition::ExactBindings,
        ))
    }
}

impl GuardedDrivers for Device<'_> {
    fn observe(&self, bus: &BusId) -> Result<Binding, UsbError> {
        assert_eq!(bus, &self.j.key.incarnation.busid);
        Ok(match &*self.state.lock().unwrap() {
            Binding::Local {
                device,
                configuration,
                drivers,
            } => Binding::Local {
                device: device.clone(),
                configuration: *configuration,
                drivers: drivers.clone(),
            },
            Binding::Owned { owner, lease } => Binding::Owned {
                owner: owner.clone(),
                lease: *lease,
            },
        })
    }
    fn settle(&self, _: &LeaseKey) -> Result<(), UsbError> {
        if self.replace {
            let mut replacement = self.j.key.clone();
            replacement.incarnation.devnum += 1;
            *self.state.lock().unwrap() = Binding::Owned {
                owner: replacement,
                lease: HANDLE,
            };
        }
        if self.unsettled {
            return Err(UsbError::new(UsbErrorKind::Unsettled, "busy"));
        }
        Ok(())
    }
}

// The guardian takes and immediately rechecks lease locks. An unrelated
// fork can hold a duplicate until exec, so run each case in its own test process.
macro_rules! guardian_case {
    ($name:ident, $helper:ident) => {
        #[test]
        fn $name() {
            run_isolated(
                concat!("guardian_tests::", stringify!($helper)),
                concat!("ROBOTOU_RESULT ", stringify!($name)),
                None,
            );
        }
    };
}

guardian_case!(
    control_loss_stop_replay_and_deadline_all_restore,
    isolated_control_loss
);

#[test]
#[ignore]
fn isolated_control_loss() {
    if !is_isolated_helper("guardian_tests::isolated_control_loss") {
        return;
    }
    for reason in [
        End::ControlLost,
        End::Stop,
        End::InvalidControl,
        End::Expired,
    ] {
        let (_tmp, anchor, _) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let mut device = Device::new(&store);
        let (mut ui, stream) = UnixStream::pair().unwrap();
        let j = &device.j;
        if reason == End::ControlLost {
            ui.shutdown(std::net::Shutdown::Write).unwrap();
        } else {
            let renew = HelperFrame::Control(Box::new(ControlFrame::Renew(Renew {
                session_id: j.session_id.clone(),
                lease: HANDLE,
                key: j.key.clone(),
                counter: 8,
            })));
            write_helper_frame(&mut ui, &renew).unwrap();
            if reason == End::InvalidControl {
                write_helper_frame(&mut ui, &renew).unwrap();
            }
            if reason == End::Stop {
                write_helper_frame(
                    &mut ui,
                    &HelperFrame::Control(Box::new(ControlFrame::StopLease(StopLease {
                        session_id: j.session_id.clone(),
                        lease: HANDLE,
                        key: j.key.clone(),
                        counter: 9,
                    }))),
                )
                .unwrap();
            }
        }
        device.expire = reason == End::Expired;
        assert_eq!(device.run(stream).unwrap(), reason);
        assert_eq!(device.restores.load(Ordering::SeqCst), 1);
        assert!(store.inspect_recovery("boot-a", uid()).unwrap().is_empty());
    }
    println!("ROBOTOU_RESULT control_loss_stop_replay_and_deadline_all_restore");
}

guardian_case!(
    foreign_device_or_unsettled_worker_prevents_restoration,
    isolated_foreign_device
);

#[test]
#[ignore]
fn isolated_foreign_device() {
    if !is_isolated_helper("guardian_tests::isolated_foreign_device") {
        return;
    }
    for replace in [false, true] {
        let (_tmp, anchor, _) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let mut device = Device::new(&store);
        device.replace = replace;
        device.unsettled = !replace;
        let (ui, stream) = UnixStream::pair().unwrap();
        drop(ui);
        assert_eq!(
            device.run(stream).unwrap_err().kind,
            UsbErrorKind::RecoveryRequired
        );
        assert_eq!(device.phase(), JournalPhase::RecoveryRequired);
        assert!(device.recover().is_err());
        assert_eq!(device.restores.load(Ordering::SeqCst), 0);
    }
    println!("ROBOTOU_RESULT foreign_device_or_unsettled_worker_prevents_restoration");
}

guardian_case!(
    successful_return_without_matching_readback_is_retryable,
    isolated_readback_retry
);

#[test]
#[ignore]
fn isolated_readback_retry() {
    if !is_isolated_helper("guardian_tests::isolated_readback_retry") {
        return;
    }
    let (_tmp, anchor, _) = fixture();
    let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
    let mut device = Device::new(&store);
    device.fail_restore = true;
    let (ui, stream) = UnixStream::pair().unwrap();
    drop(ui);
    assert_eq!(
        device.run(stream).unwrap_err().kind,
        UsbErrorKind::RecoveryRequired
    );
    assert_eq!(device.phase(), JournalPhase::RecoveryRequired);
    assert!(recover_one(&store, &device, &device.j.journal_id, "boot-b", uid()).is_err());
    assert!(recover_one(&store, &device, &device.j.journal_id, "boot-a", uid() + 1).is_err());
    device.fail_restore = false;
    device.recover().unwrap();
    assert_eq!(device.restores.load(Ordering::SeqCst), 2);
    assert!(store.inspect_recovery("boot-a", uid()).unwrap().is_empty());
    println!("ROBOTOU_RESULT successful_return_without_matching_readback_is_retryable");
}

guardian_case!(
    interrupted_binding_requires_an_independent_ownership_observation,
    isolated_binding
);

#[test]
#[ignore]
fn isolated_binding() {
    if !is_isolated_helper("guardian_tests::isolated_binding") {
        return;
    }
    let (_tmp, anchor, _) = fixture();
    let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
    let device = Device::new(&store);
    let mut j = device.j.clone();
    store.create_record(&j).unwrap();
    let op = journal_operation(&j);
    store
        .write_intent(&mut j, JournalPhase::BindIntent, op)
        .unwrap();
    *device.state.lock().unwrap() = Binding::Owned {
        owner: j.key,
        lease: HANDLE,
    };
    device.recover().unwrap();
    assert_eq!(device.restores.load(Ordering::SeqCst), 1);
    assert!(store.inspect_recovery("boot-a", uid()).unwrap().is_empty());
    println!("ROBOTOU_RESULT interrupted_binding_requires_an_independent_ownership_observation");
}

guardian_case!(
    stale_receipts_do_not_authorize_a_transition,
    isolated_stale_receipts
);

#[test]
#[ignore]
fn isolated_stale_receipts() {
    if !is_isolated_helper("guardian_tests::isolated_stale_receipts") {
        return;
    }
    for bind in [true, false] {
        let (_tmp, anchor, _) = fixture();
        let store = RootJournalStore::for_test(&anchor, uid()).unwrap();
        let mut device = Device::new(&store);
        device.stale_bind = bind;
        device.stale_restore = !bind;
        let (ui, stream) = UnixStream::pair().unwrap();
        drop(ui);
        let error = device.run(stream).unwrap_err();
        if bind {
            assert_eq!(error.kind, UsbErrorKind::Bind);
        } else {
            assert_eq!(error.kind, UsbErrorKind::RecoveryRequired);
            assert_eq!(device.phase(), JournalPhase::RecoveryRequired);
            device.recover().unwrap();
        }
        assert_eq!(device.restores.load(Ordering::SeqCst), 1);
        assert!(store.inspect_recovery("boot-a", uid()).unwrap().is_empty());
    }
    println!("ROBOTOU_RESULT stale_receipts_do_not_authorize_a_transition");
}

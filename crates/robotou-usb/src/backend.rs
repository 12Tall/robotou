use crate::{
    BusId, DeviceIncarnation, DriverSnapshot, HelperRole, JournalId, LeaseHandle, LeaseKey,
    SysfsRead, UsbDevice, UsbError, UsbErrorKind, VhciPort,
};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Whether a command is an ordinary read-only user command or a fixed privileged helper action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privilege {
    User,
    RootHelper,
}

/// A shell-free command description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemCommand {
    pub program: String,
    pub args: Vec<String>,
    pub privilege: Privilege,
    pub timeout: Duration,
    pub output_limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandOutput {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub trait RunningCommand: Send {
    fn wait(&mut self) -> Result<CommandOutput, UsbError>;
    fn cancel(&mut self) -> Result<(), UsbError>;
}

pub trait CommandRunner: Send + Sync {
    fn spawn(&self, spec: &SystemCommand) -> Result<Box<dyn RunningCommand>, UsbError>;
}

/// A command seam that refuses unscripted effects and records exact argv/privilege intent.
#[derive(Clone, Default)]
pub struct FakeCommandRunner {
    inner: Arc<Mutex<FakeCommandState>>,
}

#[derive(Default)]
struct FakeCommandState {
    scripted: VecDeque<Result<CommandOutput, UsbError>>,
    spawned: Vec<SystemCommand>,
}

impl FakeCommandRunner {
    pub fn push(&self, result: Result<CommandOutput, UsbError>) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .scripted
            .push_back(result);
    }

    pub fn spawned(&self) -> Vec<SystemCommand> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .spawned
            .clone()
    }
}

struct FakeRunningCommand {
    result: Option<Result<CommandOutput, UsbError>>,
    cancelled: bool,
}

impl RunningCommand for FakeRunningCommand {
    fn wait(&mut self) -> Result<CommandOutput, UsbError> {
        if self.cancelled {
            return Err(UsbError::new(
                UsbErrorKind::Cancelled,
                "fake command was cancelled",
            ));
        }
        self.result.take().unwrap_or_else(|| {
            Err(UsbError::new(
                UsbErrorKind::Command,
                "fake command was already waited",
            ))
        })
    }

    fn cancel(&mut self) -> Result<(), UsbError> {
        self.cancelled = true;
        Ok(())
    }
}

impl CommandRunner for FakeCommandRunner {
    fn spawn(&self, spec: &SystemCommand) -> Result<Box<dyn RunningCommand>, UsbError> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.spawned.push(spec.clone());
        let result = state.scripted.pop_front().ok_or_else(|| {
            UsbError::new(
                UsbErrorKind::Command,
                "unscripted fake command effect refused",
            )
        })?;
        Ok(Box::new(FakeRunningCommand {
            result: Some(result),
            cancelled: false,
        }))
    }
}

/// Scriptable read-only sysfs seam. Unscripted calls fail rather than touching the host.
#[derive(Clone, Default)]
pub struct FakeSysfs {
    inner: Arc<Mutex<FakeSysfsState>>,
}

#[derive(Default)]
struct FakeSysfsState {
    inventories: VecDeque<Result<Vec<UsbDevice>, UsbError>>,
    snapshots: HashMap<BusId, Result<DriverSnapshot, UsbError>>,
    ports: VecDeque<Result<Vec<VhciPort>, UsbError>>,
}

impl FakeSysfs {
    pub fn push_inventory(&self, result: Result<Vec<UsbDevice>, UsbError>) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .inventories
            .push_back(result);
    }

    pub fn set_snapshot(&self, busid: BusId, result: Result<DriverSnapshot, UsbError>) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshots
            .insert(busid, result);
    }

    pub fn push_ports(&self, result: Result<Vec<VhciPort>, UsbError>) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ports
            .push_back(result);
    }
}

impl SysfsRead for FakeSysfs {
    fn inventory(&self) -> Result<Vec<UsbDevice>, UsbError> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .inventories
            .pop_front()
            .unwrap_or_else(|| {
                Err(UsbError::new(
                    UsbErrorKind::Inventory,
                    "unscripted fake sysfs inventory refused",
                ))
            })
    }

    fn snapshot(&self, busid: &BusId) -> Result<DriverSnapshot, UsbError> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshots
            .get(busid)
            .cloned()
            .unwrap_or_else(|| {
                Err(UsbError::new(
                    UsbErrorKind::Inventory,
                    "unscripted fake sysfs snapshot refused",
                ))
            })
    }

    fn vhci_ports(&self) -> Result<Vec<VhciPort>, UsbError> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ports
            .pop_front()
            .unwrap_or_else(|| {
                Err(UsbError::new(
                    UsbErrorKind::Inventory,
                    "unscripted fake VHCI inventory refused",
                ))
            })
    }
}

pub trait Clock: Send + Sync {
    fn now(&self) -> Duration;
}

/// Deterministic monotonic time for lease and cancellation tests.
#[derive(Clone, Default)]
pub struct VirtualClock {
    now: Arc<Mutex<Duration>>,
}

impl VirtualClock {
    pub fn advance(&self, duration: Duration) {
        let mut now = self
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *now = now.saturating_add(duration);
    }

    /// Move virtual time forward to `value`. Earlier values are ignored.
    pub fn set(&self, value: Duration) {
        let mut now = self
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *now = (*now).max(value);
    }
}

impl Clock for VirtualClock {
    fn now(&self) -> Duration {
        *self
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub trait HelperProcess: Send {
    fn stdin(&mut self) -> Result<&mut (dyn Write + Send), UsbError>;
    fn stdout(&mut self) -> Result<&mut (dyn Read + Send), UsbError>;
    fn stderr(&mut self) -> Result<&mut (dyn Read + Send), UsbError>;
    fn terminate(&mut self) -> Result<(), UsbError>;
    fn wait(&mut self) -> Result<i32, UsbError>;
}

pub trait HelperSpawner: Send + Sync {
    fn spawn(&self, role: HelperRole) -> Result<Box<dyn HelperProcess>, UsbError>;
}

pub trait JournalStore: Send + Sync {
    fn create(&self, journal: &JournalId, bytes: &[u8]) -> Result<(), UsbError>;
    fn read(&self, journal: &JournalId) -> Result<Vec<u8>, UsbError>;
    fn replace(&self, journal: &JournalId, bytes: &[u8]) -> Result<(), UsbError>;
    fn remove(&self, journal: &JournalId) -> Result<(), UsbError>;
}

pub trait LeaseLocks: Send + Sync {
    fn acquire_export(&self) -> Result<(), UsbError>;
    fn acquire_device(&self, busid: &BusId) -> Result<(), UsbError>;
    fn release_device(&self, busid: &BusId) -> Result<(), UsbError>;
}

pub trait UsbKernel: Send + Sync {
    fn bind_owned(&self, lease: LeaseHandle, key: &LeaseKey)
        -> Result<DeviceIncarnation, UsbError>;
    fn restore_owned(
        &self,
        lease: LeaseHandle,
        key: &LeaseKey,
        snapshot: &DriverSnapshot,
    ) -> Result<DeviceIncarnation, UsbError>;
}

pub trait SafetyProbe: Send + Sync {
    fn check(&self, key: &LeaseKey) -> Result<(), UsbError>;
}

pub trait SocketStream: Read + Write + Send {}
impl<T: Read + Write + Send> SocketStream for T {}

pub type ConnectedSocketPair = (Box<dyn SocketStream>, Box<dyn SocketStream>);

pub trait SocketFactory: Send + Sync {
    fn connected_ipv4_pair(&self, bind: SocketAddrV4) -> Result<ConnectedSocketPair, UsbError>;
}

fn unscripted_fake(name: &str) -> UsbError {
    UsbError::new(
        UsbErrorKind::Command,
        format!("unscripted fake {name} effect refused"),
    )
}

#[derive(Debug, Default)]
pub struct StrictFakeHelperSpawner;
impl HelperSpawner for StrictFakeHelperSpawner {
    fn spawn(&self, _role: HelperRole) -> Result<Box<dyn HelperProcess>, UsbError> {
        Err(unscripted_fake("helper spawn"))
    }
}

#[derive(Debug, Default)]
pub struct StrictFakeJournalStore;
impl JournalStore for StrictFakeJournalStore {
    fn create(&self, _journal: &JournalId, _bytes: &[u8]) -> Result<(), UsbError> {
        Err(unscripted_fake("journal create"))
    }
    fn read(&self, _journal: &JournalId) -> Result<Vec<u8>, UsbError> {
        Err(unscripted_fake("journal read"))
    }
    fn replace(&self, _journal: &JournalId, _bytes: &[u8]) -> Result<(), UsbError> {
        Err(unscripted_fake("journal replace"))
    }
    fn remove(&self, _journal: &JournalId) -> Result<(), UsbError> {
        Err(unscripted_fake("journal remove"))
    }
}

#[derive(Debug, Default)]
pub struct StrictFakeLeaseLocks;
impl LeaseLocks for StrictFakeLeaseLocks {
    fn acquire_export(&self) -> Result<(), UsbError> {
        Err(unscripted_fake("export lock"))
    }
    fn acquire_device(&self, _busid: &BusId) -> Result<(), UsbError> {
        Err(unscripted_fake("device lock"))
    }
    fn release_device(&self, _busid: &BusId) -> Result<(), UsbError> {
        Err(unscripted_fake("device unlock"))
    }
}

#[derive(Debug, Default)]
pub struct StrictFakeUsbKernel;
impl UsbKernel for StrictFakeUsbKernel {
    fn bind_owned(
        &self,
        _lease: LeaseHandle,
        _key: &LeaseKey,
    ) -> Result<DeviceIncarnation, UsbError> {
        Err(unscripted_fake("kernel bind"))
    }
    fn restore_owned(
        &self,
        _lease: LeaseHandle,
        _key: &LeaseKey,
        _snapshot: &DriverSnapshot,
    ) -> Result<DeviceIncarnation, UsbError> {
        Err(unscripted_fake("kernel restore"))
    }
}

#[derive(Debug, Default)]
pub struct StrictFakeSafetyProbe;
impl SafetyProbe for StrictFakeSafetyProbe {
    fn check(&self, _key: &LeaseKey) -> Result<(), UsbError> {
        Err(unscripted_fake("safety probe"))
    }
}

#[derive(Debug, Default)]
pub struct StrictFakeSocketFactory;
impl SocketFactory for StrictFakeSocketFactory {
    fn connected_ipv4_pair(&self, _bind: SocketAddrV4) -> Result<ConnectedSocketPair, UsbError> {
        Err(unscripted_fake("socket creation"))
    }
}

pub const LOOPBACK_ANY_PORT: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);

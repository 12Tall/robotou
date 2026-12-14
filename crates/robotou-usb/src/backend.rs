use crate::{
    AttemptTicket, BusId, DeviceIncarnation, DriverSnapshot, HelperRole, JournalId, LeaseHandle,
    LeaseKey, SysfsRead, UsbDevice, UsbError, UsbErrorKind, VhciPort,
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
    /// Optional descriptor that wakes a poll-based supervisor after injected time advances.
    fn poll_fd(&self) -> Option<i32> {
        None
    }
    fn consume_poll_wake(&self) {}
}

/// Production monotonic clock.
#[derive(Clone)]
pub struct RealClock {
    origin: std::time::Instant,
}

impl Default for RealClock {
    fn default() -> Self {
        Self {
            origin: std::time::Instant::now(),
        }
    }
}

impl Clock for RealClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
}

/// Deterministic monotonic time for lease and cancellation tests.
#[derive(Clone)]
pub struct VirtualClock {
    now: Arc<Mutex<Duration>>,
    #[cfg(target_os = "linux")]
    wake: Arc<VirtualClockWake>,
}

#[cfg(target_os = "linux")]
struct VirtualClockWake {
    read: std::os::fd::OwnedFd,
    write: Mutex<std::os::fd::OwnedFd>,
}

impl Default for VirtualClock {
    fn default() -> Self {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::FromRawFd as _;
            let mut fds = [0; 2];
            assert_eq!(
                unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) },
                0
            );
            Self {
                now: Arc::new(Mutex::new(Duration::ZERO)),
                wake: Arc::new(VirtualClockWake {
                    read: unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) },
                    write: Mutex::new(unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) }),
                }),
            }
        }
        #[cfg(not(target_os = "linux"))]
        Self {
            now: Arc::new(Mutex::new(Duration::ZERO)),
        }
    }
}

impl VirtualClock {
    pub fn advance(&self, duration: Duration) {
        let mut now = self
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *now = now.saturating_add(duration);
        drop(now);
        self.wake_poll();
    }

    /// Move virtual time forward to `value`. Earlier values are ignored.
    pub fn set(&self, value: Duration) {
        let mut now = self
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *now = (*now).max(value);
        drop(now);
        self.wake_poll();
    }

    fn wake_poll(&self) {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd as _;
            let byte = [1_u8];
            let fd = self
                .wake
                .write
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_raw_fd();
            loop {
                if unsafe { libc::write(fd, byte.as_ptr().cast(), 1) } >= 0 {
                    break;
                }
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    break;
                }
            }
        }
    }
}

impl Clock for VirtualClock {
    fn now(&self) -> Duration {
        *self
            .now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(target_os = "linux")]
    fn poll_fd(&self) -> Option<i32> {
        use std::os::fd::AsRawFd as _;
        Some(self.wake.read.as_raw_fd())
    }

    #[cfg(target_os = "linux")]
    fn consume_poll_wake(&self) {
        use std::os::fd::AsRawFd as _;
        let mut bytes = [0_u8; 64];
        loop {
            let result = unsafe {
                libc::read(
                    self.wake.read.as_raw_fd(),
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                )
            };
            if result > 0 {
                continue;
            }
            if result == -1
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            break;
        }
    }
}

pub(crate) mod helper_sealed {
    pub trait Process {}
    pub trait Spawner {}
}

/// Spawn-issued admission proof. Its fields and constructor are private to this crate, so an
/// outside implementation cannot relabel a credential-bearing process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnBinding {
    broker_id: u64,
    ticket_id: u64,
    endpoint: crate::Endpoint,
    op: crate::OpId,
    generation: u64,
}

impl SpawnBinding {
    pub(crate) fn for_ticket(ticket: &AttemptTicket) -> Self {
        Self {
            broker_id: ticket.broker_id(),
            ticket_id: ticket.id(),
            endpoint: ticket.endpoint().clone(),
            op: ticket.op().clone(),
            generation: ticket.generation(),
        }
    }

    pub(crate) fn matches(&self, ticket: &AttemptTicket) -> bool {
        *self == Self::for_ticket(ticket)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct HelperPollFds {
    pub stdin: Option<i32>,
    pub stdout: Option<i32>,
    pub stderr: Option<i32>,
    pub pidfd: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessSettlement {
    Settled(i32),
    Unsettled,
}

/// Sealed streaming helper process. Production has exactly one implementation; test-only fakes
/// can implement the seal inside this crate.
pub trait HelperProcess: helper_sealed::Process + Send {
    fn binding(&self) -> &SpawnBinding;
    fn poll_fds(&self) -> HelperPollFds;
    fn write_stdin(&mut self, bytes: &[u8]) -> std::io::Result<usize>;
    fn close_stdin(&mut self);
    fn take_stdout(&mut self) -> Result<Box<dyn Read + Send>, UsbError>;
    fn restore_stdout(&mut self, stdout: Box<dyn Read + Send>) -> Result<(), UsbError>;
    fn signal_leader(&mut self, signal: i32) -> Result<(), UsbError>;
    fn signal_group(&mut self, signal: i32) -> Result<(), UsbError>;
    fn reap_nonblocking(&mut self) -> Result<Option<i32>, UsbError>;
    fn handoff_unreaped(&mut self) -> Result<(), UsbError>;
    #[cfg(test)]
    fn test_exit_input_handled(&self) {}
}

pub trait HelperSpawner: helper_sealed::Spawner + Send + Sync {
    fn spawn(
        &self,
        ticket: &AttemptTicket,
        role: HelperRole,
    ) -> Result<Box<dyn HelperProcess>, UsbError>;
}

pub trait JournalStore: Send + Sync {
    fn create(&self, journal: &JournalId, bytes: &[u8]) -> Result<(), UsbError>;
    fn read(&self, journal: &JournalId) -> Result<Vec<u8>, UsbError>;
    fn replace(&self, journal: &JournalId, bytes: &[u8]) -> Result<(), UsbError>;
    fn remove(&self, journal: &JournalId) -> Result<(), UsbError>;
}

/// An owned advisory lock. Dropping the guard releases the flock while retaining its inode.
pub trait LeaseLockGuard: Send {}

pub trait LeaseLocks: Send + Sync {
    fn acquire_export(&self) -> Result<Box<dyn LeaseLockGuard>, UsbError>;
    fn acquire_mutation(&self) -> Result<Box<dyn LeaseLockGuard>, UsbError>;
    fn acquire_device(&self, busid: &BusId) -> Result<Box<dyn LeaseLockGuard>, UsbError>;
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

#[cfg(test)]
#[derive(Debug, Default)]
pub struct StrictFakeHelperSpawner;
#[cfg(test)]
impl helper_sealed::Spawner for StrictFakeHelperSpawner {}
#[cfg(test)]
impl HelperSpawner for StrictFakeHelperSpawner {
    fn spawn(
        &self,
        _ticket: &AttemptTicket,
        _role: HelperRole,
    ) -> Result<Box<dyn HelperProcess>, UsbError> {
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
    fn acquire_export(&self) -> Result<Box<dyn LeaseLockGuard>, UsbError> {
        Err(unscripted_fake("export lock"))
    }
    fn acquire_mutation(&self) -> Result<Box<dyn LeaseLockGuard>, UsbError> {
        Err(unscripted_fake("mutation lock"))
    }
    fn acquire_device(&self, _busid: &BusId) -> Result<Box<dyn LeaseLockGuard>, UsbError> {
        Err(unscripted_fake("device lock"))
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

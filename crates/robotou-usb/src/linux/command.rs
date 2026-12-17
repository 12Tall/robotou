use crate::{
    BusId, Clock, CommandOutput, CommandRunner, CommandSettlement, Privilege, RealClock,
    RunningCommand, SystemCommand, UsbError, UsbErrorKind, WorkerIdentity,
};
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Duration;

pub const TOOL_OUTPUT_LIMIT: usize = 16 * 1024;
pub const VERSION_OUTPUT_LIMIT: usize = 4 * 1024;
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_LINKS: usize = 8;
pub const TRUSTED_TOOL_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemTool {
    Sudo,
    Usbip,
    Modprobe,
}

impl SystemTool {
    fn name(self) -> &'static str {
        match self {
            Self::Sudo => "sudo",
            Self::Usbip => "usbip",
            Self::Modprobe => "modprobe",
        }
    }

    fn candidates(self) -> &'static [&'static str] {
        match self {
            Self::Sudo => &["/usr/bin/sudo", "/bin/sudo"],
            Self::Usbip => &[
                "/usr/sbin/usbip",
                "/usr/bin/usbip",
                "/sbin/usbip",
                "/bin/usbip",
            ],
            Self::Modprobe => &["/usr/sbin/modprobe", "/sbin/modprobe", "/usr/bin/modprobe"],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemToolPaths {
    sudo: PathBuf,
    usbip: PathBuf,
    modprobe: PathBuf,
}

impl SystemToolPaths {
    pub(crate) fn resolve() -> Result<Self, UsbError> {
        Self::with_resolver(&ToolResolver::production())
    }

    fn with_resolver(resolver: &ToolResolver) -> Result<Self, UsbError> {
        Ok(Self {
            sudo: resolver.resolve(SystemTool::Sudo)?,
            usbip: resolver.resolve(SystemTool::Usbip)?,
            modprobe: resolver.resolve(SystemTool::Modprobe)?,
        })
    }

    pub(crate) fn sudo(&self) -> &Path {
        &self.sudo
    }

    #[allow(dead_code)]
    pub(crate) fn usbip(&self) -> &Path {
        &self.usbip
    }

    #[allow(dead_code)]
    pub(crate) fn modprobe(&self) -> &Path {
        &self.modprobe
    }

    #[cfg(test)]
    pub(crate) fn from_fixture(root: &Path, owner: u32) -> Result<Self, UsbError> {
        Self::with_resolver(&ToolResolver {
            fixture_root: Some(root.to_path_buf()),
            required_owner: owner,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProbe {
    pub sudo: bool,
    pub usbip: bool,
    pub modprobe: bool,
    pub usbip_version: Option<String>,
}

pub(crate) fn resolve_system_tool(tool: SystemTool) -> Result<PathBuf, UsbError> {
    ToolResolver::production().resolve(tool)
}

pub fn probe_tools() -> ToolProbe {
    let sudo = resolve_system_tool(SystemTool::Sudo).is_ok();
    let modprobe = resolve_system_tool(SystemTool::Modprobe).is_ok();
    let usbip_path = resolve_system_tool(SystemTool::Usbip).ok();
    let usbip_version = usbip_path.as_ref().and_then(|path| {
        let runner = LinuxCommandRunner::new();
        let output = runner
            .run(&SystemCommand {
                program: path.to_string_lossy().into_owned(),
                args: vec!["--version".into()],
                privilege: Privilege::User,
                timeout: COMMAND_TIMEOUT,
                output_limit: VERSION_OUTPUT_LIMIT,
            })
            .ok()?;
        (output.status == 0 && recognized_usbip_version(&output.stdout))
            .then(|| bounded_text(&output.stdout))
    });
    ToolProbe {
        sudo,
        usbip: usbip_path.is_some(),
        modprobe,
        usbip_version,
    }
}

#[derive(Debug, Clone)]
struct ToolResolver {
    fixture_root: Option<PathBuf>,
    required_owner: u32,
}

impl ToolResolver {
    fn production() -> Self {
        Self {
            fixture_root: None,
            required_owner: 0,
        }
    }

    fn visible(&self, logical: &Path) -> PathBuf {
        match &self.fixture_root {
            Some(root) => root.join(logical.strip_prefix("/").unwrap_or(logical)),
            None => logical.to_path_buf(),
        }
    }

    fn candidates(&self, tool: SystemTool) -> Vec<PathBuf> {
        let mut values: Vec<_> = tool.candidates().iter().map(PathBuf::from).collect();
        if tool == SystemTool::Usbip {
            let linux_tools = self.visible(Path::new("/usr/lib/linux-tools"));
            if let Ok(entries) = fs::read_dir(linux_tools) {
                let mut distro = entries
                    .filter_map(Result::ok)
                    .map(|entry| {
                        Path::new("/usr/lib/linux-tools")
                            .join(entry.file_name())
                            .join("usbip")
                    })
                    .collect::<Vec<_>>();
                distro.sort();
                values.extend(distro);
            }
        }
        values
    }

    fn resolve(&self, tool: SystemTool) -> Result<PathBuf, UsbError> {
        let mut rejected = None;
        for logical in self.candidates(tool) {
            let visible = self.visible(&logical);
            if fs::symlink_metadata(&visible).is_err() {
                continue;
            }
            match self.validate_chain(&logical) {
                Ok(path) => return Ok(path),
                Err(error) => rejected = Some(error),
            }
        }
        Err(rejected.unwrap_or_else(|| {
            UsbError::new(
                UsbErrorKind::MissingTool,
                format!("trusted {} is not installed", tool.name()),
            )
        }))
    }

    fn validate_chain(&self, initial: &Path) -> Result<PathBuf, UsbError> {
        let mut logical = normalize_absolute(initial)?;
        for followed in 0..=MAX_LINKS {
            self.validate_directories(&logical)?;
            let visible = self.visible(&logical);
            let metadata = fs::symlink_metadata(&visible).map_err(command_io)?;
            validate_metadata(&visible, &metadata, self.required_owner, false)?;
            if metadata.file_type().is_symlink() {
                if followed == MAX_LINKS {
                    return Err(untrusted(&visible));
                }
                let target = fs::read_link(&visible).map_err(command_io)?;
                logical = if target.is_absolute() {
                    normalize_absolute(&target)?
                } else {
                    normalize_absolute(&logical.parent().unwrap_or(Path::new("/")).join(target))?
                };
                if !trusted_target(&logical) {
                    return Err(untrusted(&self.visible(&logical)));
                }
                continue;
            }
            if !metadata.is_file() || metadata.mode() & 0o111 == 0 || !trusted_target(&logical) {
                return Err(untrusted(&visible));
            }
            return Ok(visible);
        }
        unreachable!()
    }

    fn validate_directories(&self, logical: &Path) -> Result<(), UsbError> {
        let mut current = PathBuf::from("/");
        if self.fixture_root.is_none() {
            let boundary = self.visible(&current);
            let metadata = fs::symlink_metadata(&boundary).map_err(command_io)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(untrusted(&boundary));
            }
            validate_metadata(&boundary, &metadata, self.required_owner, false)?;
        }
        for component in logical.parent().unwrap_or(Path::new("/")).components() {
            if let Component::Normal(part) = component {
                current.push(part);
                let visible = self.visible(&current);
                let metadata = fs::symlink_metadata(&visible).map_err(command_io)?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(untrusted(&visible));
                }
                validate_metadata(&visible, &metadata, self.required_owner, false)?;
            }
        }
        Ok(())
    }
}

fn normalize_absolute(path: &Path) -> Result<PathBuf, UsbError> {
    if !path.is_absolute() {
        return Err(untrusted(path));
    }
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                if !out.pop() {
                    return Err(untrusted(path));
                }
            }
            Component::Prefix(_) => return Err(untrusted(path)),
        }
    }
    Ok(out)
}

fn trusted_target(path: &Path) -> bool {
    matches!(path.parent(), Some(parent) if matches!(parent.to_str(), Some("/usr/bin" | "/usr/sbin" | "/bin" | "/sbin")))
        || path
            .strip_prefix("/usr/lib/linux-tools")
            .ok()
            .is_some_and(|rest| rest.components().count() == 2)
}

fn validate_metadata(
    path: &Path,
    metadata: &fs::Metadata,
    owner: u32,
    _executable: bool,
) -> Result<(), UsbError> {
    // Linux symlink mode bits are always 0777 and are not used for access checks. Ownership of
    // the link plus the checked parent directories and target provides the writable-chain check.
    if metadata.uid() != owner
        || (!metadata.file_type().is_symlink() && metadata.mode() & 0o022 != 0)
    {
        return Err(untrusted(path));
    }
    Ok(())
}

fn untrusted(path: &Path) -> UsbError {
    UsbError::new(
        UsbErrorKind::UntrustedTool,
        format!("untrusted system tool path: {}", path.display()),
    )
}

fn command_io(error: std::io::Error) -> UsbError {
    let kind = if error.kind() == std::io::ErrorKind::NotFound {
        UsbErrorKind::MissingTool
    } else {
        UsbErrorKind::Command
    };
    UsbError::new(kind, format!("system tool error: {error}"))
}

fn operation_allowed(tool: SystemTool, args: &[String]) -> bool {
    match (tool, args) {
        (SystemTool::Usbip, [version]) => version == "--version",
        (SystemTool::Usbip, [operation, busid_flag, busid]) => {
            matches!(operation.as_str(), "bind" | "unbind")
                && busid_flag == "--busid"
                && BusId::parse(busid).is_ok()
        }
        (SystemTool::Modprobe, [separator, module]) => separator == "--" && module == "usbip-host",
        (SystemTool::Sudo, _) => false,
        _ => false,
    }
}

fn recognized_usbip_version(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes.len() <= VERSION_OUTPUT_LIMIT
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_graphic() || byte.is_ascii_whitespace())
        && bytes
            .windows(5)
            .any(|window| window.eq_ignore_ascii_case(b"usbip"))
}

fn bounded_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

#[cfg(test)]
use super::process::LifecycleEvent;

#[derive(Clone)]
pub struct LinuxCommandRunner {
    allowed: Vec<(SystemTool, PathBuf)>,
    enforce_operations: bool,
    clock: Arc<dyn Clock>,
    #[cfg(test)]
    test_clock: Option<crate::VirtualClock>,
    #[cfg(test)]
    lifecycle: Arc<Mutex<Vec<LifecycleEvent>>>,
    #[cfg(test)]
    process_context: super::process::TestProcessContext,
    #[cfg(test)]
    trigger: Option<Arc<TestTrigger>>,
    #[cfg(test)]
    drain_started: Arc<AtomicBool>,
    #[cfg(test)]
    cleanup_deadline_established: Arc<AtomicBool>,
    #[cfg(test)]
    cleanup_advance_armed: Arc<AtomicBool>,
    #[cfg(test)]
    spawn_attempted: Arc<AtomicBool>,
}

#[cfg(test)]
#[derive(Debug)]
struct TestTrigger {
    read: Arc<std::os::fd::OwnedFd>,
    write: Mutex<std::os::fd::OwnedFd>,
}

#[cfg(test)]
impl TestTrigger {
    fn new() -> Self {
        use std::os::fd::FromRawFd as _;
        let mut fds = [0; 2];
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) },
            0
        );
        Self {
            read: Arc::new(unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) }),
            write: Mutex::new(unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) }),
        }
    }

    fn fire(&self) {
        let byte = [1_u8];
        let fd = self.write.lock().unwrap().as_raw_fd();
        assert_eq!(unsafe { libc::write(fd, byte.as_ptr().cast(), 1) }, 1);
    }
}

impl std::fmt::Debug for LinuxCommandRunner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LinuxCommandRunner")
            .field("allowed", &self.allowed)
            .field("enforce_operations", &self.enforce_operations)
            .finish_non_exhaustive()
    }
}

impl Default for LinuxCommandRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxCommandRunner {
    pub fn new() -> Self {
        let allowed = [SystemTool::Sudo, SystemTool::Usbip, SystemTool::Modprobe]
            .into_iter()
            .filter_map(|tool| resolve_system_tool(tool).ok().map(|path| (tool, path)))
            .collect();
        Self {
            allowed,
            enforce_operations: true,
            clock: Arc::new(RealClock::default()),
            #[cfg(test)]
            test_clock: None,
            #[cfg(test)]
            lifecycle: Arc::new(Mutex::new(Vec::new())),
            #[cfg(test)]
            process_context: super::process::TestProcessContext::new(),
            #[cfg(test)]
            trigger: None,
            #[cfg(test)]
            drain_started: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            cleanup_deadline_established: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            cleanup_advance_armed: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            spawn_attempted: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    fn for_test(program: &Path, fixture: &super::process::ProcessFixture) -> Self {
        let test_clock = crate::VirtualClock::default();
        let clock: Arc<dyn Clock> = Arc::new(test_clock.clone());
        let process_context = fixture.context_with_clock(clock.clone());
        Self {
            allowed: vec![(SystemTool::Usbip, program.to_path_buf())],
            enforce_operations: false,
            clock,
            test_clock: Some(test_clock),
            lifecycle: process_context.oracle.clone(),
            process_context,
            trigger: Some(Arc::new(TestTrigger::new())),
            drain_started: Arc::new(AtomicBool::new(false)),
            cleanup_deadline_established: Arc::new(AtomicBool::new(false)),
            cleanup_advance_armed: Arc::new(AtomicBool::new(false)),
            spawn_attempted: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    fn cleanup_transition_for_test(&self) -> Arc<AtomicBool> {
        self.cleanup_deadline_established.clone()
    }

    #[cfg(test)]
    fn expire_for_test(&self) {
        self.trigger.as_ref().expect("fixture trigger").fire();
        self.test_clock
            .as_ref()
            .expect("fixture semantic clock")
            .advance(Duration::from_secs(3_600));
    }

    #[cfg(test)]
    fn from_fixture(
        root: &Path,
        owner: u32,
        fixture: &super::process::ProcessFixture,
    ) -> Result<Self, UsbError> {
        let resolver = ToolResolver {
            fixture_root: Some(root.to_path_buf()),
            required_owner: owner,
        };
        let allowed = [SystemTool::Sudo, SystemTool::Usbip, SystemTool::Modprobe]
            .into_iter()
            .map(|tool| resolver.resolve(tool).map(|path| (tool, path)))
            .collect::<Result<_, _>>()?;
        let test_clock = crate::VirtualClock::default();
        let clock: Arc<dyn Clock> = Arc::new(test_clock.clone());
        let process_context = fixture.context_with_clock(clock.clone());
        Ok(Self {
            allowed,
            enforce_operations: true,
            clock,
            test_clock: Some(test_clock),
            lifecycle: process_context.oracle.clone(),
            process_context,
            trigger: None,
            drain_started: Arc::new(AtomicBool::new(false)),
            cleanup_deadline_established: Arc::new(AtomicBool::new(false)),
            cleanup_advance_armed: Arc::new(AtomicBool::new(false)),
            spawn_attempted: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn run(&self, spec: &SystemCommand) -> Result<CommandOutput, UsbError> {
        self.spawn(spec)?.wait()
    }
}

impl CommandRunner for LinuxCommandRunner {
    fn spawn(&self, spec: &SystemCommand) -> Result<Box<dyn RunningCommand>, UsbError> {
        use super::process::{set_nonblocking, ManagedChild, SpawnAdmission};
        let program = Path::new(&spec.program);
        if !program.is_absolute()
            || program
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(UsbError::new(
                UsbErrorKind::UntrustedTool,
                "system command path must be absolute",
            ));
        }
        let tool = self
            .allowed
            .iter()
            .find_map(|(tool, allowed)| (allowed == program).then_some(*tool))
            .ok_or_else(|| {
                UsbError::new(
                    UsbErrorKind::UntrustedTool,
                    "command is not a resolved trusted system tool",
                )
            })?;
        if self.enforce_operations && !operation_allowed(tool, &spec.args) {
            return Err(UsbError::new(
                UsbErrorKind::Command,
                "system tool operation is not in the USB allowlist",
            ));
        }
        let ceiling = if tool == SystemTool::Usbip && spec.args.as_slice() == ["--version"] {
            VERSION_OUTPUT_LIMIT
        } else {
            TOOL_OUTPUT_LIMIT
        };
        let limit = spec.output_limit.min(ceiling);
        let mut command = Command::new(program);
        command
            .arg0(tool.name())
            .args(&spec.args)
            .current_dir("/")
            .env_clear()
            .env("LC_ALL", "C")
            .env("PATH", TRUSTED_TOOL_PATH)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let admission = {
            #[cfg(test)]
            {
                SpawnAdmission::with_context(&self.process_context)?
            }
            #[cfg(not(test))]
            {
                SpawnAdmission::acquire_with_clock(self.clock.clone())?
            }
        };
        let mut attempts = 0_u16;
        let mut child = loop {
            #[cfg(test)]
            self.spawn_attempted.store(true, AtomicOrdering::Release);
            match command.spawn() {
                Ok(child) => break child,
                Err(error)
                    if !self.enforce_operations
                        && error.raw_os_error() == Some(libc::ETXTBSY)
                        && attempts < 1000 =>
                {
                    attempts += 1;
                    std::hint::spin_loop();
                }
                Err(error) => return Err(command_io(error)),
            }
        };
        let group = child.id() as i32;
        let stdout = child.stdout.take().ok_or_else(|| {
            UsbError::new(UsbErrorKind::Command, "command stdout pipe is unavailable")
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            UsbError::new(UsbErrorKind::Command, "command stderr pipe is unavailable")
        })?;
        let stdout_fd = stdout.as_raw_fd();
        let stderr_fd = stderr.as_raw_fd();
        let managed = ManagedChild::new(child, group, admission)?;
        let mut running = LinuxRunningCommand {
            managed,
            stdout: Some(stdout),
            stderr: Some(stderr),
            stdout_bytes: Vec::with_capacity(limit.min(4096)),
            stderr_bytes: Vec::with_capacity(limit.min(4096)),
            limit,
            timeout: spec.timeout,
            started: self.clock.now(),
            clock: self.clock.clone(),
            waited: false,
            settled: false,
            stdout_nonblocking: false,
            stderr_nonblocking: false,
            pipe_uncertainty: false,
            settlement: CommandSettlement::Running,
            #[cfg(test)]
            trigger: self.trigger.clone(),
            #[cfg(test)]
            drain_started: self.drain_started.clone(),
            #[cfg(test)]
            cleanup_deadline_established: self.cleanup_deadline_established.clone(),
            #[cfg(test)]
            cleanup_advance_armed: self.cleanup_advance_armed.clone(),
            #[cfg(test)]
            test_clock: self.test_clock.clone(),
        };
        let setup = set_nonblocking(stdout_fd).and_then(|_| {
            running.stdout_nonblocking = true;
            set_nonblocking(stderr_fd)
        });
        match setup {
            Ok(()) => running.stderr_nonblocking = true,
            Err(error) => {
                if !running.stdout_nonblocking {
                    running.stdout.take();
                }
                if !running.stderr_nonblocking {
                    running.stderr.take();
                }
                running.pipe_uncertainty = true;
                return match running.settle_loop(Some(error)) {
                    Ok(_) => unreachable!("setup failure cannot produce command output"),
                    Err(error) => Err(error),
                };
            }
        }
        Ok(Box::new(running))
    }
}

struct LinuxRunningCommand {
    managed: super::process::ManagedChild,
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
    stdout_bytes: Vec<u8>,
    stderr_bytes: Vec<u8>,
    limit: usize,
    timeout: Duration,
    started: Duration,
    clock: Arc<dyn Clock>,
    waited: bool,
    settled: bool,
    stdout_nonblocking: bool,
    stderr_nonblocking: bool,
    pipe_uncertainty: bool,
    settlement: CommandSettlement,
    #[cfg(test)]
    trigger: Option<Arc<TestTrigger>>,
    #[cfg(test)]
    drain_started: Arc<AtomicBool>,
    #[cfg(test)]
    cleanup_deadline_established: Arc<AtomicBool>,
    #[cfg(test)]
    cleanup_advance_armed: Arc<AtomicBool>,
    #[cfg(test)]
    test_clock: Option<crate::VirtualClock>,
}

impl LinuxRunningCommand {
    fn signal_group(&mut self) -> Result<(), UsbError> {
        self.managed.signal_group(libc::SIGKILL)
    }

    fn read_pipe<R: Read>(
        pipe: &mut Option<R>,
        kept: &mut Vec<u8>,
        limit: usize,
    ) -> Result<bool, UsbError> {
        let Some(reader) = pipe.as_mut() else {
            return Ok(true);
        };
        let mut scratch = [0_u8; 4096];
        let mut budget: usize = 64 * 1024;
        let mut retention_room = limit;
        while budget > 0 {
            match reader.read(&mut scratch) {
                Ok(0) => {
                    pipe.take();
                    return Ok(true);
                }
                Ok(read) => {
                    budget = budget.saturating_sub(read);
                    let retained = read.min(retention_room);
                    kept.extend_from_slice(&scratch[..retained]);
                    retention_room = retention_room.saturating_sub(retained);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(command_io(error)),
            }
        }
        Ok(false)
    }

    fn finish_reap(&mut self) -> Result<Option<i32>, UsbError> {
        let status = self.managed.reap_nonblocking()?;
        Ok(status)
    }

    fn handoff(&mut self) -> Result<(), UsbError> {
        self.managed.handoff()
    }

    fn settle_loop(&mut self, mut terminal: Option<UsbError>) -> Result<CommandOutput, UsbError> {
        let command_deadline = self.started.saturating_add(self.timeout);
        let mut cleanup_deadline = None;
        let mut exit_observed = false;
        let mut killed = false;
        let mut status = None;
        loop {
            let now = self.clock.now();
            #[cfg(test)]
            let triggered = self.trigger.as_ref().is_some_and(|trigger| {
                let mut byte = [0_u8; 16];
                (unsafe {
                    libc::read(
                        trigger.read.as_raw_fd(),
                        byte.as_mut_ptr().cast(),
                        byte.len(),
                    )
                }) > 0
            });
            #[cfg(not(test))]
            let triggered = false;
            if terminal.is_none() && !exit_observed && (triggered || now >= command_deadline) {
                terminal = Some(UsbError::new(
                    UsbErrorKind::CommandTimeout,
                    "system command timed out and was settled",
                ));
            }
            if (terminal.is_some() || exit_observed) && !killed {
                if let Err(error) = self.signal_group() {
                    terminal.get_or_insert(error);
                }
                killed = true;
                cleanup_deadline = Some(now.saturating_add(PIPE_DRAIN_TIMEOUT));
                #[cfg(test)]
                self.cleanup_deadline_established
                    .store(true, AtomicOrdering::Release);
                #[cfg(test)]
                if self
                    .cleanup_advance_armed
                    .swap(false, AtomicOrdering::AcqRel)
                {
                    self.test_clock
                        .as_ref()
                        .expect("fixture semantic clock")
                        .advance(PIPE_DRAIN_TIMEOUT);
                }
            }
            if killed && status.is_none() {
                match self.finish_reap() {
                    Ok(value) => status = value,
                    Err(error) => {
                        terminal.get_or_insert(error);
                    }
                }
            }
            if self.stdout.is_none() && self.stderr.is_none() {
                if let Some(status) = status {
                    self.settled = true;
                    if self.pipe_uncertainty {
                        self.settlement = CommandSettlement::Unsettled;
                        return Err(UsbError::new(
                            UsbErrorKind::Unsettled,
                            "command output pipes were not proven nonblocking and closed",
                        ));
                    }
                    self.settlement = CommandSettlement::ReapedAndDrained;
                    if let Some(error) = terminal {
                        return Err(error);
                    }
                    return Ok(CommandOutput {
                        status,
                        stdout: std::mem::take(&mut self.stdout_bytes),
                        stderr: std::mem::take(&mut self.stderr_bytes),
                    });
                }
            }
            if cleanup_deadline.is_some_and(|deadline| now >= deadline) {
                if status.is_none() {
                    let _ = self.handoff();
                }
                self.settled = true;
                self.settlement = CommandSettlement::Unsettled;
                return Err(UsbError::new(
                    UsbErrorKind::Unsettled,
                    "command ownership or output pipes did not settle before the deadline",
                ));
            }

            let stdout_fd = self.stdout.as_ref().map(AsRawFd::as_raw_fd);
            let stderr_fd = self.stderr.as_ref().map(AsRawFd::as_raw_fd);
            let mut fds = Vec::with_capacity(4);
            if let Some(fd) = stdout_fd {
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN | libc::POLLHUP,
                    revents: 0,
                });
            }
            if let Some(fd) = stderr_fd {
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN | libc::POLLHUP,
                    revents: 0,
                });
            }
            if status.is_none() {
                fds.push(libc::pollfd {
                    fd: self.managed.pidfd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            #[cfg(test)]
            if let Some(trigger) = &self.trigger {
                fds.push(libc::pollfd {
                    fd: trigger.read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            if let Some(fd) = self.clock.poll_fd() {
                fds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let deadline = cleanup_deadline.unwrap_or(command_deadline);
            let timeout = deadline
                .saturating_sub(self.clock.now())
                .as_millis()
                .min(i32::MAX as u128) as i32;
            #[cfg(test)]
            if stdout_fd.is_some() || stderr_fd.is_some() {
                self.drain_started.store(true, AtomicOrdering::Release);
            }
            if let Err(error) = super::process::poll_retry(&mut fds, timeout) {
                terminal.get_or_insert(error);
                continue;
            }
            if self.clock.poll_fd().is_some() {
                self.clock.consume_poll_wake();
            }
            if let Some(fd) = stdout_fd {
                if fds.iter().any(|poll| poll.fd == fd && poll.revents != 0) {
                    let remaining = self.limit.saturating_sub(
                        self.stdout_bytes
                            .len()
                            .saturating_add(self.stderr_bytes.len()),
                    );
                    if let Err(error) =
                        Self::read_pipe(&mut self.stdout, &mut self.stdout_bytes, remaining)
                    {
                        terminal.get_or_insert(error);
                    }
                }
            }
            if let Some(fd) = stderr_fd {
                if fds.iter().any(|poll| poll.fd == fd && poll.revents != 0) {
                    let remaining = self.limit.saturating_sub(
                        self.stdout_bytes
                            .len()
                            .saturating_add(self.stderr_bytes.len()),
                    );
                    if let Err(error) =
                        Self::read_pipe(&mut self.stderr, &mut self.stderr_bytes, remaining)
                    {
                        terminal.get_or_insert(error);
                    }
                }
            }
            if status.is_none()
                && fds.iter().any(|fd| {
                    fd.fd == self.managed.pidfd()
                        && fd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
                })
            {
                exit_observed = true;
            }
        }
    }
}

impl RunningCommand for LinuxRunningCommand {
    fn identity(&self) -> Option<WorkerIdentity> {
        self.managed.identity()
    }

    fn settlement(&self) -> CommandSettlement {
        self.settlement
    }

    fn wait(&mut self) -> Result<CommandOutput, UsbError> {
        if self.waited {
            return Err(UsbError::new(
                UsbErrorKind::Command,
                "command was already waited",
            ));
        }
        self.waited = true;
        self.settle_loop(None)
    }

    fn cancel(&mut self) -> Result<(), UsbError> {
        if self.waited {
            return Ok(());
        }
        self.waited = true;
        self.settle_loop(Some(UsbError::new(
            UsbErrorKind::Cancelled,
            "system command was cancelled",
        )))
        .map(|_| ())
    }
}

impl Drop for LinuxRunningCommand {
    fn drop(&mut self) {
        if !self.settled {
            self.waited = true;
            let _ = self.settle_loop(Some(UsbError::new(
                UsbErrorKind::Cancelled,
                "system command was dropped",
            )));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolDiagnostic {
    MissingTool,
    MissingModule,
    PasswordRequired,
    RequireTty,
    Policy,
    AuthenticationRejected,
    Unknown,
}

pub fn classify_c_locale_diagnostic(stderr: &[u8]) -> ToolDiagnostic {
    if contains(stderr, b"a password is required") {
        ToolDiagnostic::PasswordRequired
    } else if contains(stderr, b"no tty present")
        || contains(stderr, b"a terminal is required")
        || contains(stderr, b"sorry, you must have a tty to run sudo")
    {
        ToolDiagnostic::RequireTty
    } else if [
        b"is not in the sudoers file".as_slice(),
        b"not allowed to execute",
        b"may not run sudo",
        b"PAM",
        b"conversation",
    ]
    .iter()
    .any(|needle| contains(stderr, needle))
    {
        ToolDiagnostic::Policy
    } else if contains(stderr, b"Sorry, try again.")
        || contains(stderr, b"incorrect password attempt")
    {
        ToolDiagnostic::AuthenticationRejected
    } else if contains(stderr, b"Module ") && contains(stderr, b" not found") {
        ToolDiagnostic::MissingModule
    } else if contains(stderr, b"command not found")
        || contains(stderr, b"No such file or directory")
    {
        ToolDiagnostic::MissingTool
    } else {
        ToolDiagnostic::Unknown
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::Ordering;

    fn executable(path: &Path, body: &str) {
        static NEXT_FIXTURE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let staging = path.with_extension(format!(
            "fixture-{}",
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&staging, body).unwrap();
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(staging, path).unwrap();
    }
    fn fixture() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for tool in ["usr/bin/sudo", "usr/sbin/usbip", "usr/sbin/modprobe"] {
            executable(&root.path().join(tool), "#!/bin/sh\nexit 0\n");
        }
        for directory in ["usr", "usr/bin", "usr/sbin"] {
            fs::set_permissions(
                root.path().join(directory),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        root
    }

    #[test]
    fn trusted_resolution_follows_safe_links_dispatchers_and_skips_rejected_candidates() {
        let uid = unsafe { libc::geteuid() };
        let root = fixture();
        fs::remove_file(root.path().join("usr/sbin/modprobe")).unwrap();
        executable(&root.path().join("usr/bin/kmod"), "#!/bin/sh\nexit 0\n");
        symlink("../bin/kmod", root.path().join("usr/sbin/modprobe")).unwrap();
        fs::remove_file(root.path().join("usr/sbin/usbip")).unwrap();
        symlink("/usr/bin/usbip-real", root.path().join("usr/sbin/usbip")).unwrap();
        executable(
            &root.path().join("usr/bin/usbip-real"),
            "#!/bin/sh\nexit 0\n",
        );
        let paths = SystemToolPaths::from_fixture(root.path(), uid).unwrap();
        assert!(paths.modprobe.ends_with("usr/bin/kmod"));
        assert!(paths.usbip.ends_with("usr/bin/usbip-real"));

        fs::set_permissions(
            root.path().join("usr/bin/usbip-real"),
            fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        executable(&root.path().join("usr/bin/usbip"), "#!/bin/sh\nexit 0\n");
        let paths = SystemToolPaths::from_fixture(root.path(), uid).unwrap();
        assert!(paths.usbip.ends_with("usr/bin/usbip"));

        let root = fixture();
        fs::remove_file(root.path().join("usr/sbin/usbip")).unwrap();
        executable(
            &root.path().join("usr/lib/linux-tools/6.8/usbip"),
            "#!/bin/sh\nexit 0\n",
        );
        for directory in ["usr/lib", "usr/lib/linux-tools", "usr/lib/linux-tools/6.8"] {
            fs::set_permissions(
                root.path().join(directory),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let paths = SystemToolPaths::from_fixture(root.path(), uid).unwrap();
        assert!(paths.usbip.ends_with("usr/lib/linux-tools/6.8/usbip"));
    }

    #[test]
    fn trusted_resolution_rejects_owner_modes_untrusted_links_and_missing() {
        let uid = unsafe { libc::geteuid() };
        let root = fixture();
        assert_eq!(
            SystemToolPaths::from_fixture(root.path(), uid + 1)
                .unwrap_err()
                .kind,
            UsbErrorKind::UntrustedTool
        );
        fs::set_permissions(
            root.path().join("usr/sbin/usbip"),
            fs::Permissions::from_mode(0o775),
        )
        .unwrap();
        assert_eq!(
            SystemToolPaths::from_fixture(root.path(), uid)
                .unwrap_err()
                .kind,
            UsbErrorKind::UntrustedTool
        );
        let root = fixture();
        fs::remove_file(root.path().join("usr/bin/sudo")).unwrap();
        symlink("/tmp/true", root.path().join("usr/bin/sudo")).unwrap();
        assert_eq!(
            SystemToolPaths::from_fixture(root.path(), uid)
                .unwrap_err()
                .kind,
            UsbErrorKind::UntrustedTool
        );
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            SystemToolPaths::from_fixture(root.path(), uid)
                .unwrap_err()
                .kind,
            UsbErrorKind::MissingTool
        );
    }

    #[test]
    fn resolver_accepts_exactly_eight_links() {
        let uid = unsafe { libc::geteuid() };
        let root = fixture();
        fs::remove_file(root.path().join("usr/bin/sudo")).unwrap();
        symlink("sudo-0", root.path().join("usr/bin/sudo")).unwrap();
        for index in 0..7 {
            let target = if index == 6 {
                "sudo-real".to_owned()
            } else {
                format!("sudo-{}", index + 1)
            };
            symlink(target, root.path().join(format!("usr/bin/sudo-{index}"))).unwrap();
        }
        executable(
            &root.path().join("usr/bin/sudo-real"),
            "#!/bin/sh\nexit 0\n",
        );
        let paths = SystemToolPaths::from_fixture(root.path(), uid).unwrap();
        assert!(paths.sudo.ends_with("usr/bin/sudo-real"));
    }

    #[test]
    fn resolver_rejects_loops_excess_depth_and_writable_directories() {
        let uid = unsafe { libc::geteuid() };
        let root = fixture();
        fs::remove_file(root.path().join("usr/bin/sudo")).unwrap();
        symlink("sudo-loop", root.path().join("usr/bin/sudo")).unwrap();
        symlink("sudo", root.path().join("usr/bin/sudo-loop")).unwrap();
        assert_eq!(
            SystemToolPaths::from_fixture(root.path(), uid)
                .unwrap_err()
                .kind,
            UsbErrorKind::UntrustedTool
        );

        let root = fixture();
        fs::remove_file(root.path().join("usr/bin/sudo")).unwrap();
        for index in 0..=MAX_LINKS {
            let from = root.path().join(format!("usr/bin/sudo-{index}"));
            let target = if index == MAX_LINKS {
                "sudo-real".to_owned()
            } else {
                format!("sudo-{}", index + 1)
            };
            symlink(target, from).unwrap();
        }
        symlink("sudo-0", root.path().join("usr/bin/sudo")).unwrap();
        executable(
            &root.path().join("usr/bin/sudo-real"),
            "#!/bin/sh\nexit 0\n",
        );
        assert_eq!(
            SystemToolPaths::from_fixture(root.path(), uid)
                .unwrap_err()
                .kind,
            UsbErrorKind::UntrustedTool
        );

        let root = fixture();
        fs::set_permissions(
            root.path().join("usr/sbin"),
            fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert_eq!(
            SystemToolPaths::from_fixture(root.path(), uid)
                .unwrap_err()
                .kind,
            UsbErrorKind::UntrustedTool
        );
    }

    fn usb_supervision_threads() -> Vec<String> {
        fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| fs::read_to_string(entry.path().join("comm")).ok())
            .map(|name| name.trim().to_owned())
            .filter(|name| name.starts_with("robotou-usb-"))
            .collect()
    }

    #[test]
    fn finished_command_leaves_no_supervision_thread_except_the_single_reaper() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let program = root.as_path().join("usbip");
        executable(&program, "#!/bin/sh\nexit 0\n");
        LinuxCommandRunner::for_test(&program, &fixture)
            .run(&SystemCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec![],
                privilege: Privilege::User,
                timeout: Duration::from_secs(5),
                output_limit: 16,
            })
            .unwrap();
        let threads = usb_supervision_threads();
        assert!(threads.iter().all(|name| {
            "robotou-usb-reaper".starts_with(name) || "robotou-usb-test-watchdog".starts_with(name)
        }));
    }

    #[test]
    fn nonzero_exit_preserves_side_effect_and_status() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let program = root.as_path().join("usbip");
        let side_effect = root.as_path().join("side-effect");
        executable(
            &program,
            &format!(
                "#!/bin/sh\nprintf changed > '{}'\nexit 7\n",
                side_effect.display()
            ),
        );
        let output = LinuxCommandRunner::for_test(&program, &fixture)
            .run(&SystemCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec![],
                privilege: Privilege::RootHelper,
                timeout: Duration::from_secs(5),
                output_limit: 16,
            })
            .unwrap();
        assert_eq!(output.status, 7);
        assert_eq!(fs::read(side_effect).unwrap(), b"changed");
    }

    #[test]
    fn runner_enforces_production_allowlist_arg0_environment_and_ceiling() {
        let process_fixture = super::super::process::ProcessFixture::new();
        let uid = unsafe { libc::geteuid() };
        let root = fixture();
        executable(&root.path().join("usr/sbin/usbip"), "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$0\" \"$LC_ALL\" \"$PATH\" \"$PWD\"\ni=0; while [ $i -lt 20000 ]; do printf x; i=$((i+1)); done\n");
        let runner = LinuxCommandRunner::from_fixture(root.path(), uid, &process_fixture).unwrap();
        let program = runner
            .allowed
            .iter()
            .find(|(tool, _)| *tool == SystemTool::Usbip)
            .unwrap()
            .1
            .to_string_lossy()
            .into_owned();
        let output = runner
            .run(&SystemCommand {
                program: program.clone(),
                args: vec!["bind".into(), "--busid".into(), "1-2".into()],
                privilege: Privilege::RootHelper,
                timeout: Duration::from_secs(2),
                output_limit: usize::MAX,
            })
            .unwrap();
        assert_eq!(output.stdout.len(), TOOL_OUTPUT_LIMIT);
        assert!(String::from_utf8_lossy(&output.stdout)
            .contains(&format!("|C|{TRUSTED_TOOL_PATH}|/\n")));
        let error = runner
            .spawn(&SystemCommand {
                program,
                args: vec!["list".into()],
                privilege: Privilege::User,
                timeout: Duration::from_secs(1),
                output_limit: 1,
            })
            .err()
            .unwrap();
        assert_eq!(error.kind, UsbErrorKind::Command);
    }

    #[test]
    fn finite_runner_sets_real_logical_arg0() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let source = root.as_path().join("fixture.rs");
        let program = root.as_path().join("differently-named-target");
        fs::write(
            &source,
            "fn main() { print!(\"{}\", std::env::args_os().next().unwrap().to_string_lossy()); }",
        )
        .unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        assert!(fixture
            .command_status(Command::new(rustc).arg(&source).arg("-o").arg(&program))
            .unwrap()
            .success());
        let output = LinuxCommandRunner::for_test(&program, &fixture)
            .run(&SystemCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec![],
                privilege: Privilege::User,
                timeout: Duration::from_secs(5),
                output_limit: 16,
            })
            .unwrap();
        assert_eq!(output.stdout, b"usbip");
    }

    #[test]
    fn aggregate_output_cap_is_shared_across_both_pipes() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let program = root.as_path().join("both-pipes");
        executable(
            &program,
            "#!/bin/sh\ni=0; while [ $i -lt 20000 ]; do printf o; printf e >&2; i=$((i+1)); done\n",
        );
        let runner = LinuxCommandRunner::for_test(&program, &fixture);
        let mut running = runner
            .spawn(&SystemCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec![],
                privilege: Privilege::RootHelper,
                timeout: Duration::from_secs(5),
                output_limit: usize::MAX,
            })
            .unwrap();
        let identity = running
            .identity()
            .expect("runner exposes owned worker identity");
        assert!(identity.pid > 0);
        assert_eq!(identity.start_time_ticks, 424_242);
        assert_eq!(running.settlement(), CommandSettlement::Running);
        let output = running.wait().unwrap();
        assert_eq!(output.stdout.len() + output.stderr.len(), TOOL_OUTPUT_LIMIT);
        assert_eq!(running.identity(), Some(identity));
        assert_eq!(running.settlement(), CommandSettlement::ReapedAndDrained);
        let lifecycle = runner
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert!(lifecycle.iter().all(|event| match event {
            super::super::process::LifecycleEvent::Signal(pid)
            | super::super::process::LifecycleEvent::Reap(pid)
            | super::super::process::LifecycleEvent::Handoff(pid)
            | super::super::process::LifecycleEvent::WaitFailure(pid) => {
                *pid == identity.pid as i32
            }
        }));
        assert!(matches!(
            lifecycle.last(),
            Some(super::super::process::LifecycleEvent::Reap(pid))
                if *pid == identity.pid as i32
        ));
        for limit in [7, 0] {
            let output = runner
                .run(&SystemCommand {
                    program: program.to_string_lossy().into_owned(),
                    args: vec![],
                    privilege: Privilege::RootHelper,
                    timeout: Duration::from_secs(5),
                    output_limit: limit,
                })
                .unwrap();
            assert_eq!(output.stdout.len() + output.stderr.len(), limit);
        }
    }

    #[test]
    fn unknown_identity_adds_no_signal_or_handoff_before_acknowledged_completion() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let program = root.as_path().join("identity-handoff");
        let ready = root.as_path().join("ready");
        let release = root.as_path().join("release");
        let completed = root.as_path().join("completed");
        fifo(&release);
        executable(
            &program,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nIFS= read -r _ < '{}'\nprintf done > '{}'\nexit 23\n",
                ready.display(),
                release.display(),
                completed.display()
            ),
        );

        let mut runner = LinuxCommandRunner::for_test(&program, &fixture);
        let (context, signal_effects) = fixture.recorded_signal_context();
        runner.process_context = context.with_identity_failure_after(ready.clone());
        runner.lifecycle = runner.process_context.oracle.clone();
        let mut running = runner
            .spawn(&SystemCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec![],
                privilege: Privilege::RootHelper,
                timeout: Duration::from_secs(5),
                output_limit: 16,
            })
            .unwrap();

        assert_eq!(running.identity(), None);
        let pid = fs::read_to_string(&ready).unwrap().parse::<i32>().unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        assert_eq!(signal_effects.count(), 0);
        assert!(runner
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty());

        fixture.release_fifo(&release);
        wait_ready(&fixture, &completed);
        let output = running.wait().unwrap();
        assert_eq!(output.status, 23);
        assert_eq!(running.settlement(), CommandSettlement::ReapedAndDrained);
        assert_eq!(signal_effects.count(), 1);
        let lifecycle = runner
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert!(matches!(
            lifecycle.as_slice(),
            [
                super::super::process::LifecycleEvent::Signal(event_pid),
                super::super::process::LifecycleEvent::Reap(reap_pid)
            ] if *event_pid == pid && *reap_pid == pid
        ));
    }

    #[test]
    fn malformed_and_error_process_identity_remain_unknown_after_runner_reap() {
        fn run(
            identity_result: Option<std::io::Result<Vec<u8>>>,
        ) -> (
            Option<WorkerIdentity>,
            Vec<super::super::process::LifecycleEvent>,
        ) {
            let fixture = super::super::process::ProcessFixture::new();
            let root = fixture.tempdir();
            let program = root.as_path().join("identity-observation");
            executable(
                &program,
                "#!/bin/sh\ni=0; while [ $i -lt 20000 ]; do printf o; printf e >&2; i=$((i+1)); done\n",
            );
            let mut runner = LinuxCommandRunner::for_test(&program, &fixture);
            if let Some(identity_result) = identity_result {
                runner.process_context = runner
                    .process_context
                    .clone()
                    .with_identity_result(identity_result);
                runner.lifecycle = runner.process_context.oracle.clone();
            }
            let mut running = runner
                .spawn(&SystemCommand {
                    program: program.to_string_lossy().into_owned(),
                    args: vec![],
                    privilege: Privilege::RootHelper,
                    timeout: Duration::from_secs(5),
                    output_limit: 16,
                })
                .unwrap();
            let identity = running.identity();
            let output = running.wait().unwrap();
            assert_eq!(output.stdout.len() + output.stderr.len(), 16);
            assert_eq!(running.identity(), identity);
            assert_eq!(running.settlement(), CommandSettlement::ReapedAndDrained);
            let lifecycle = runner
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            (identity, lifecycle)
        }

        fn event_kinds(events: &[super::super::process::LifecycleEvent]) -> Vec<&'static str> {
            events
                .iter()
                .map(|event| match event {
                    super::super::process::LifecycleEvent::Signal(_) => "signal",
                    super::super::process::LifecycleEvent::Reap(_) => "reap",
                    super::super::process::LifecycleEvent::Handoff(_) => "handoff",
                    super::super::process::LifecycleEvent::WaitFailure(_) => "wait-failure",
                })
                .collect()
        }

        let (known, baseline) = run(None);
        assert!(known.is_some());
        for identity_result in [
            Ok(b"malformed process stat".to_vec()),
            Err(std::io::Error::from_raw_os_error(libc::EIO)),
        ] {
            let (identity, lifecycle) = run(Some(identity_result));
            assert_eq!(identity, None);
            assert_eq!(event_kinds(&lifecycle), event_kinds(&baseline));
        }
    }

    #[test]
    fn version_ceiling_is_four_kib() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let program = root.as_path().join("usbip");
        executable(
            &program,
            "#!/bin/sh\ni=0; while [ $i -lt 10000 ]; do printf x; printf y >&2; i=$((i+1)); done\n",
        );
        let runner = LinuxCommandRunner::for_test(&program, &fixture);
        let output = runner
            .run(&SystemCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec!["--version".into()],
                privilege: Privilege::User,
                timeout: Duration::from_secs(2),
                output_limit: usize::MAX,
            })
            .unwrap();
        assert_eq!(
            output.stdout.len() + output.stderr.len(),
            VERSION_OUTPUT_LIMIT
        );
        for limit in [9, 0] {
            let output = runner
                .run(&SystemCommand {
                    program: program.to_string_lossy().into_owned(),
                    args: vec!["--version".into()],
                    privilege: Privilege::User,
                    timeout: Duration::from_secs(2),
                    output_limit: limit,
                })
                .unwrap();
            assert_eq!(output.stdout.len() + output.stderr.len(), limit);
        }
    }

    fn fifo(path: &Path) {
        let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    fn wait_ready(fixture: &super::super::process::ProcessFixture, marker: &Path) {
        fixture.wait_until("readiness marker timed out", || marker.exists());
    }

    fn assert_signal_precedes_reap(events: &Arc<Mutex<Vec<LifecycleEvent>>>) {
        let events = events.lock().unwrap();
        let mut released = false;
        let mut saw_signal = false;
        for event in events.iter() {
            match event {
                LifecycleEvent::Signal(_) => {
                    assert!(!released, "signal followed reap or handoff: {events:?}");
                    saw_signal = true;
                }
                LifecycleEvent::Reap(_) | LifecycleEvent::Handoff(_) => {
                    assert!(!released, "multiple identity releases: {events:?}");
                    released = true;
                }
                LifecycleEvent::WaitFailure(_) => {}
            }
        }
        assert!(saw_signal, "no group signal was recorded: {events:?}");
        assert!(
            released,
            "identity was never reaped or handed off: {events:?}"
        );
    }

    #[test]
    fn lifecycle_oracle_rejects_signal_after_reap_without_sending_one() {
        let events = Arc::new(Mutex::new(vec![
            LifecycleEvent::Signal(7),
            LifecycleEvent::Reap(7),
            LifecycleEvent::Signal(7),
        ]));
        assert!(std::panic::catch_unwind(|| assert_signal_precedes_reap(&events)).is_err());
    }

    fn assert_lock_contended(path: &Path) {
        use std::os::fd::AsRawFd as _;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            -1,
            "fixture announced readiness before taking its flock"
        );
    }

    fn advance_cleanup_after_drain(
        _fixture: &super::super::process::ProcessFixture,
        runner: &LinuxCommandRunner,
        _name: &str,
    ) {
        runner
            .cleanup_advance_armed
            .store(true, AtomicOrdering::Release);
    }

    fn lock_is_released(path: &Path) -> bool {
        use std::os::fd::AsRawFd as _;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
    }

    fn assert_lock_released(fixture: &super::super::process::ProcessFixture, path: &Path) {
        fixture.wait_until("worker retained its flock", || lock_is_released(path));
    }

    #[test]
    fn cleanup_clock_uses_the_deadline_transition_not_a_poll_transition() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let program = root.join("unused");
        executable(&program, "#!/bin/sh\nexit 0\n");
        let runner = LinuxCommandRunner::for_test(&program, &fixture);
        runner.drain_started.store(true, AtomicOrdering::Release);
        assert!(!runner
            .cleanup_transition_for_test()
            .load(AtomicOrdering::Acquire));
    }

    #[test]
    fn timeout_kills_process_group_and_descendant_holding_pipes() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let program = root.as_path().join("supervisor");
        let ready = root.as_path().join("ready-fifo");
        let lock = root.as_path().join("worker.lock");
        fs::write(&lock, b"").unwrap();
        executable(
            &program,
            &format!(
                "#!/bin/sh\n( exec 9<>'{}'; flock -x 9 || exit 70; printf x > '{}'; while :; do :; done ) &\nwait\n",
                lock.display(),
                ready.display()
            ),
        );
        let runner = LinuxCommandRunner::for_test(&program, &fixture);
        let lifecycle = runner.lifecycle.clone();
        let mut running = runner
            .spawn(&SystemCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec![],
                privilege: Privilege::RootHelper,
                timeout: Duration::from_secs(30),
                output_limit: 16,
            })
            .unwrap();
        wait_ready(&fixture, &ready);
        assert_lock_contended(&lock);
        runner.expire_for_test();
        let error = running.wait().unwrap_err();
        assert_eq!(error.kind, UsbErrorKind::CommandTimeout);
        assert_signal_precedes_reap(&lifecycle);
        assert_lock_released(&fixture, &lock);
    }

    #[test]
    fn capacity_is_refused_before_spawn_can_have_side_effects() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let marker = root.as_path().join("spawned");
        let program = root.as_path().join("capacity");
        executable(
            &program,
            &format!("#!/bin/sh\nprintf x > '{}'\n", marker.display()),
        );
        let runner = LinuxCommandRunner::for_test(&program, &fixture);
        super::super::process::fail_next_admission();
        let error = match runner.spawn(&SystemCommand {
            program: program.to_string_lossy().into_owned(),
            args: vec![],
            privilege: Privilege::RootHelper,
            timeout: Duration::from_secs(30),
            output_limit: 16,
        }) {
            Ok(_) => panic!("capacity refusal unexpectedly spawned a command"),
            Err(error) => error,
        };
        assert_eq!(error.kind, UsbErrorKind::TooManyUnsettled);
        assert!(!runner.spawn_attempted.load(AtomicOrdering::Acquire));
        assert!(!marker.exists());
    }

    #[test]
    fn signal_failure_with_unreapable_leader_returns_unsettled_and_keeps_ownership() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let ready = root.as_path().join("ready-fifo");
        let hold = root.as_path().join("hold-fifo");
        let lock = root.as_path().join("leader.lock");
        fifo(&hold);
        fixture.release_fifo_on_drop(hold.clone());
        fs::write(&lock, b"").unwrap();
        let program = root.as_path().join("signal-failure");
        executable(
            &program,
            &format!(
                "#!/bin/sh\nexec 9<>'{}'\nflock -x 9 || exit 70\nprintf x > '{}'\nexec 8<>'{}'\nread x <&8\n",
                lock.display(),
                ready.display(),
                hold.display()
            ),
        );
        let runner = LinuxCommandRunner::for_test(&program, &fixture);
        let mut running = runner
            .spawn(&SystemCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec![],
                privilege: Privilege::RootHelper,
                timeout: Duration::from_secs(30),
                output_limit: 16,
            })
            .unwrap();
        wait_ready(&fixture, &ready);
        assert_lock_contended(&lock);
        super::super::process::fail_next_group_signal();
        advance_cleanup_after_drain(&fixture, &runner, "signal-failure-cleanup-clock");
        runner.expire_for_test();
        let identity = running.identity();
        let error = running.wait().unwrap_err();
        assert_eq!(error.kind, UsbErrorKind::Unsettled);
        assert_eq!(running.identity(), identity);
        assert_eq!(running.settlement(), CommandSettlement::Unsettled);
        fixture.release_fifo_or_terminated(&hold, || lock_is_released(&lock));
        assert_lock_released(&fixture, &lock);
    }

    #[test]
    fn fcntl_failure_closes_blocking_pipe_without_draining_escaped_holder() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let program = root.as_path().join("fcntl-failure");
        let source = root.as_path().join("fcntl-failure.rs");
        let ready = root.as_path().join("escaped-ready");
        let escaped_pid = root.as_path().join("escaped.pid");
        let registration = fixture.fake_process_rust(escaped_pid.clone());
        let hold = root.as_path().join("escaped-hold");
        let lock = root.as_path().join("escaped.lock");
        fifo(&hold);
        fixture.release_fifo_on_drop(hold.clone());
        fs::write(&lock, b"").unwrap();
        fs::write(
            &source,
            format!(
                r#"
use std::io::{{Read, Write}};
unsafe extern "C" {{ fn fork() -> i32; fn flock(fd: i32, op: i32) -> i32; fn setsid() -> i32; }}
fn main() {{
    unsafe {{
        if fork() == 0 {{
            assert!(setsid() >= 0);
            let lock = std::fs::OpenOptions::new().read(true).write(true).open({lock:?}).unwrap();
            assert_eq!(flock(std::os::fd::AsRawFd::as_raw_fd(&lock), 2), 0);
            std::io::stdout().write_all(b"x").unwrap();
            std::io::stdout().flush().unwrap();
            {registration}
            std::fs::write({ready:?}, b"x").unwrap();
            let mut fifo = std::fs::OpenOptions::new().read(true).write(true).open({hold:?}).unwrap();
            let mut byte = [0u8; 1];
            let _ = fifo.read(&mut byte);
            std::process::exit(0);
        }}
    }}
    loop {{ std::hint::spin_loop(); }}
}}
"#,
                lock = lock,
                ready = ready,
                hold = hold,
            ),
        )
        .unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        assert!(fixture
            .command_status(Command::new(rustc).arg(source).arg("-o").arg(&program))
            .unwrap()
            .success());
        let runner = LinuxCommandRunner::for_test(&program, &fixture);
        advance_cleanup_after_drain(&fixture, &runner, "fcntl-failure-cleanup-clock");
        super::super::process::fail_next_fcntl_after(ready, &fixture);
        let error = match runner.spawn(&SystemCommand {
            program: program.to_string_lossy().into_owned(),
            args: vec![],
            privilege: Privilege::RootHelper,
            timeout: Duration::from_secs(30),
            output_limit: 16,
        }) {
            Ok(_) => panic!("injected fcntl failure unexpectedly spawned a command"),
            Err(error) => error,
        };
        assert_eq!(error.kind, UsbErrorKind::Unsettled);
        assert_signal_precedes_reap(&runner.lifecycle);
        fixture.release_fifo_or_terminated(&hold, || lock_is_released(&lock));
        assert_lock_released(&fixture, &lock);
    }

    #[test]
    fn bounded_drain_turn_returns_from_continuously_readable_reader() {
        struct Endless {
            reads: usize,
        }
        impl Read for Endless {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                bytes.fill(b'x');
                Ok(bytes.len())
            }
        }
        let mut pipe = Some(Endless { reads: 0 });
        let mut kept = Vec::new();
        assert!(!LinuxRunningCommand::read_pipe(&mut pipe, &mut kept, 16).unwrap());
        assert_eq!(pipe.as_ref().unwrap().reads, 16);
        assert_eq!(kept, vec![b'x'; 16]);
    }

    #[test]
    fn continuously_readable_pipe_does_not_starve_timeout() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let ready = root.as_path().join("ready-marker");
        let program = root.as_path().join("flood");
        executable(
            &program,
            &format!(
                "#!/bin/sh\nprintf x > '{}'\nwhile :; do printf 0123456789; done\n",
                ready.display()
            ),
        );
        let runner = LinuxCommandRunner::for_test(&program, &fixture);
        let mut running = runner
            .spawn(&SystemCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec![],
                privilege: Privilege::RootHelper,
                timeout: Duration::from_secs(30),
                output_limit: 16,
            })
            .unwrap();
        wait_ready(&fixture, &ready);
        let started = runner.drain_started.clone();
        let trigger = runner.trigger.clone().unwrap();
        fixture.spawn_worker("command-timeout-trigger", move |cancel| {
            if cancel.wait_for(|| started.load(AtomicOrdering::Acquire)) {
                trigger.fire();
            }
        });
        let error = running.wait().unwrap_err();
        assert_eq!(error.kind, UsbErrorKind::CommandTimeout);
    }

    #[test]
    fn successful_completion_kills_same_group_descendant_that_closed_output_pipes() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let ready = root.as_path().join("ready-fifo");
        let hold = root.as_path().join("hold-fifo");
        let lock = root.as_path().join("worker.lock");
        fifo(&hold);
        fixture.release_fifo_on_drop(hold.clone());
        fs::write(&lock, b"").unwrap();
        let program = root.as_path().join("successful-supervisor");
        executable(
            &program,
            &format!(
                "#!/bin/sh\n( exec 9<>'{}'; flock -x 9 || exit 70; exec >/dev/null 2>/dev/null; printf x > '{}'; exec 8<>'{}'; read x <&8 ) &\nexit 0\n",
                lock.display(), ready.display(), hold.display()
            ),
        );
        let runner = LinuxCommandRunner::for_test(&program, &fixture);
        let mut running = runner
            .spawn(&SystemCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec![],
                privilege: Privilege::RootHelper,
                timeout: Duration::from_secs(30),
                output_limit: 16,
            })
            .unwrap();
        wait_ready(&fixture, &ready);
        assert_lock_contended(&lock);
        let output = running.wait().unwrap();
        assert_eq!(output.status, 0);
        assert_lock_released(&fixture, &lock);
        fixture.release_fifo_or_terminated(&hold, || lock_is_released(&lock));
    }

    #[test]
    fn completed_supervisor_with_pipe_holding_descendant_is_unsettled_and_killed() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let ready = root.as_path().join("ready-fifo");
        let escaped_pid = root.as_path().join("escaped.pid");
        let registration = fixture.fake_process_rust(escaped_pid.clone());
        let hold = root.as_path().join("hold-fifo");
        let lock = root.as_path().join("worker.lock");
        fifo(&hold);
        fixture.release_fifo_on_drop(hold.clone());
        fs::write(&lock, b"").unwrap();
        let program = root.as_path().join("short-supervisor");
        let source = root.as_path().join("short-supervisor.rs");
        fs::write(
            &source,
            format!(
                r#"
unsafe extern "C" {{ fn fork() -> i32; fn flock(fd: i32, op: i32) -> i32; fn setsid() -> i32; }}
fn main() {{
    unsafe {{
        if fork() == 0 {{
            assert!(setsid() >= 0);
            let lock = std::fs::OpenOptions::new().read(true).write(true).open({lock:?}).unwrap();
            assert_eq!(flock(std::os::fd::AsRawFd::as_raw_fd(&lock), 2), 0);
            {registration}
            std::fs::write({ready:?}, b"x").unwrap();
            let mut file = std::fs::OpenOptions::new().read(true).write(true).open({hold:?}).unwrap();
            let mut byte = [0u8; 1];
            let _ = std::io::Read::read(&mut file, &mut byte);
            std::process::exit(0);
        }}
    }}
}}
"#,
                lock = lock,
                ready = ready,
                hold = hold.to_string_lossy(),
            ),
        )
        .unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        assert!(fixture
            .command_status(Command::new(rustc).arg(source).arg("-o").arg(&program))
            .unwrap()
            .success());
        let runner = LinuxCommandRunner::for_test(&program, &fixture);
        let lifecycle = runner.lifecycle.clone();
        let mut running = runner
            .spawn(&SystemCommand {
                program: program.to_string_lossy().into_owned(),
                args: vec![],
                privilege: Privilege::RootHelper,
                timeout: Duration::from_secs(30),
                output_limit: 16,
            })
            .unwrap();
        wait_ready(&fixture, &ready);
        assert_lock_contended(&lock);
        advance_cleanup_after_drain(&fixture, &runner, "escaped-holder-cleanup-clock");
        let error = running.wait().unwrap_err();
        assert_eq!(error.kind, UsbErrorKind::Unsettled);
        assert_signal_precedes_reap(&lifecycle);
        fixture.release_fifo_or_terminated(&hold, || lock_is_released(&lock));
        assert_lock_released(&fixture, &lock);
    }

    #[test]
    fn diagnostics_are_exact_and_byte_based() {
        assert_eq!(
            classify_c_locale_diagnostic(b"sudo: sorry, you must have a tty to run sudo\n"),
            ToolDiagnostic::RequireTty
        );
        assert_eq!(
            classify_c_locale_diagnostic(b"Sorry, try again.\n"),
            ToolDiagnostic::AuthenticationRejected
        );
        assert_eq!(
            classify_c_locale_diagnostic(b"unknown bytes \xff"),
            ToolDiagnostic::Unknown
        );
        assert!(recognized_usbip_version(b"usbip 2.0\n"));
        assert!(!recognized_usbip_version(b"usbip \xff\n"));
    }
}

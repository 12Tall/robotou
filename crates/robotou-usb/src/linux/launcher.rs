use super::command::{SystemToolPaths, TRUSTED_TOOL_PATH};
use super::process::{set_nonblocking, ManagedChild, SpawnAdmission};
use crate::backend::helper_sealed;
#[cfg(test)]
use crate::RealClock;
use crate::{
    AttemptTicket, Clock, Endpoint, HelperPollFds, HelperProcess, HelperRole, HelperSpawner,
    SpawnBinding, UsbError, UsbErrorKind,
};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SudoMode {
    NonInteractive,
    PasswordStdin,
}

#[derive(Clone)]
pub struct LinuxHelperSpawner {
    mode: SudoMode,
    #[cfg(test)]
    paths: Option<(PathBuf, PathBuf)>,
    #[cfg(test)]
    process_context: super::process::TestProcessContext,
    clock: std::sync::Arc<dyn Clock>,
}

impl std::fmt::Debug for LinuxHelperSpawner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LinuxHelperSpawner")
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl LinuxHelperSpawner {
    pub fn new(mode: SudoMode, clock: std::sync::Arc<dyn Clock>) -> Result<Self, UsbError> {
        let _ = production_paths()?;
        Ok(Self {
            mode,
            #[cfg(test)]
            paths: None,
            #[cfg(test)]
            process_context: super::process::TestProcessContext::new_with_clock(clock.clone()),
            clock,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        sudo: PathBuf,
        helper: PathBuf,
        mode: SudoMode,
        fixture: &super::process::ProcessFixture,
        clock: std::sync::Arc<dyn Clock>,
    ) -> Self {
        Self {
            mode,
            paths: Some((sudo, helper)),
            process_context: fixture.context_with_clock(clock.clone()),
            clock,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_context(
        sudo: PathBuf,
        helper: PathBuf,
        mode: SudoMode,
        process_context: super::process::TestProcessContext,
    ) -> Self {
        Self {
            mode,
            paths: Some((sudo, helper)),
            clock: process_context.clock.clone(),
            process_context,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_clock(
        sudo: PathBuf,
        helper: PathBuf,
        mode: SudoMode,
        fixture: &super::process::ProcessFixture,
        clock: std::sync::Arc<dyn Clock>,
    ) -> Self {
        Self {
            mode,
            paths: Some((sudo, helper)),
            process_context: fixture.context_with_clock(clock.clone()),
            clock,
        }
    }

    #[cfg(test)]
    pub(crate) fn helper_path(&self) -> Result<PathBuf, UsbError> {
        match &self.paths {
            Some((_, helper)) => Ok(helper.clone()),
            None => production_paths().map(|(_, helper)| helper),
        }
    }
}

fn production_paths() -> Result<(PathBuf, PathBuf), UsbError> {
    let tools = SystemToolPaths::resolve()?;
    let helper = std::env::current_exe().map_err(|error| {
        UsbError::new(
            UsbErrorKind::Command,
            format!("cannot locate the running robotou: {error}"),
        )
    })?;
    if !helper.is_absolute() {
        return Err(UsbError::new(
            UsbErrorKind::Command,
            "the running robotou path is not absolute",
        ));
    }
    Ok((tools.sudo().to_path_buf(), helper))
}

impl helper_sealed::Spawner for LinuxHelperSpawner {}
impl HelperSpawner for LinuxHelperSpawner {
    fn spawn(
        &self,
        ticket: &AttemptTicket,
        role: HelperRole,
    ) -> Result<Box<dyn HelperProcess>, UsbError> {
        if !matches!(ticket.endpoint(), Endpoint::Local) {
            return Err(UsbError::new(
                UsbErrorKind::Endpoint,
                "the local sudo launcher refuses remote attempt tickets",
            ));
        }
        #[cfg(test)]
        if let Some((sudo, helper)) = &self.paths {
            let admission = SpawnAdmission::with_context(&self.process_context)?;
            return launch_with_admission(
                sudo,
                helper,
                ticket,
                role,
                self.mode,
                admission,
                &*self.clock,
            )
            .map(|child| Box::new(child) as Box<dyn HelperProcess>);
        }
        let (sudo, helper) = production_paths()?;
        launch_with_paths(&sudo, &helper, ticket, role, self.mode, self.clock.clone())
            .map(|child| Box::new(child) as Box<dyn HelperProcess>)
    }
}

fn launch_with_paths(
    sudo: &Path,
    helper: &Path,
    ticket: &AttemptTicket,
    role: HelperRole,
    mode: SudoMode,
    clock: std::sync::Arc<dyn Clock>,
) -> Result<HelperChild, UsbError> {
    let admission = SpawnAdmission::acquire_with_clock(clock.clone())?;
    launch_with_admission(sudo, helper, ticket, role, mode, admission, &*clock)
}

fn launch_with_admission(
    sudo: &Path,
    helper: &Path,
    ticket: &AttemptTicket,
    role: HelperRole,
    mode: SudoMode,
    admission: SpawnAdmission,
    clock: &dyn Clock,
) -> Result<HelperChild, UsbError> {
    if !sudo.is_absolute() || !helper.is_absolute() {
        return Err(UsbError::new(
            UsbErrorKind::UntrustedTool,
            "sudo and helper paths must be absolute",
        ));
    }
    let role = match role {
        HelperRole::Export => "export",
        HelperRole::Import => "import",
        HelperRole::Recover => "recover",
    };
    let mut command = Command::new(sudo);
    use std::os::unix::process::CommandExt as _;
    command.arg0("sudo");
    match mode {
        SudoMode::NonInteractive => {
            command.arg("-n");
        }
        SudoMode::PasswordStdin => {
            command.args(["-S", "-p", "[robotou-usb-sudo-v1]"]);
        }
    }
    command
        .arg("--")
        .arg(helper)
        .args(["__usb-helper", role])
        .current_dir("/")
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", TRUSTED_TOOL_PATH)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: setsid is async-signal-safe and failure aborts the child before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let child = command.spawn().map_err(|error| {
        let kind = if error.kind() == std::io::ErrorKind::NotFound {
            UsbErrorKind::MissingTool
        } else {
            UsbErrorKind::Command
        };
        UsbError::new(kind, format!("cannot start sudo helper: {error}"))
    })?;
    let pid = child.id() as i32;
    let mut managed = ManagedChild::new(child, pid, admission)?;
    let pipes = {
        let child = managed_child_mut(&mut managed);
        match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
            (Some(stdin), Some(stdout), Some(stderr)) => Ok((stdin, stdout, stderr)),
            _ => Err(pipe_error()),
        }
    };
    let (stdin, stdout, stderr) = match pipes {
        Ok(pipes) => pipes,
        Err(error) => return Err(settle_setup_failure(&mut managed, error, clock)),
    };
    if let Err(error) = set_nonblocking(stdin.as_raw_fd())
        .and_then(|_| set_nonblocking(stdout.as_raw_fd()))
        .and_then(|_| set_nonblocking(stderr.as_raw_fd()))
    {
        return Err(settle_setup_failure(&mut managed, error, clock));
    }
    Ok(HelperChild {
        binding: SpawnBinding::for_ticket(ticket),
        managed,
        stdin: Some(stdin),
        stdout: Some(stdout),
        stderr: Some(stderr),
    })
}

// Kept in this module so Child remains encapsulated by ManagedChild in production code.
fn managed_child_mut(managed: &mut ManagedChild) -> &mut std::process::Child {
    managed.child_mut()
}

fn pipe_error() -> UsbError {
    UsbError::new(UsbErrorKind::Command, "sudo helper pipe is unavailable")
}

fn settle_setup_failure(
    managed: &mut ManagedChild,
    original: UsbError,
    clock: &dyn Clock,
) -> UsbError {
    let _ = managed.signal_group(libc::SIGKILL);
    let deadline = clock
        .now()
        .saturating_add(std::time::Duration::from_secs(2));
    loop {
        match managed.reap_nonblocking() {
            Ok(Some(_)) => {
                return UsbError::new(
                    UsbErrorKind::Unsettled,
                    format!("sudo helper setup failed; leader reaped but output closure is unproven: {original}"),
                )
            }
            Ok(None) if clock.now() < deadline => {
                let mut fds = vec![libc::pollfd {
                    fd: managed.pidfd(),
                    events: libc::POLLIN,
                    revents: 0,
                }];
                if let Some(fd) = clock.poll_fd() {
                    fds.push(libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
                let timeout = deadline
                    .saturating_sub(clock.now())
                    .as_millis()
                    .min(i32::MAX as u128) as i32;
                let _ = super::process::poll_retry(&mut fds, timeout);
                if clock.poll_fd().is_some() {
                    clock.consume_poll_wake();
                }
            }
            Ok(None) | Err(_) => {
                let _ = managed.handoff();
                return UsbError::new(
                    UsbErrorKind::Unsettled,
                    format!("sudo helper setup failed and cleanup is still running: {original}"),
                );
            }
        }
    }
}

pub struct HelperChild {
    binding: SpawnBinding,
    managed: ManagedChild,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
}

impl std::fmt::Debug for HelperChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelperChild")
            .field("binding", &self.binding)
            .field("stdin", &self.stdin.as_ref().map(|_| "<pipe>"))
            .field("stdout", &self.stdout.as_ref().map(|_| "<pipe>"))
            .field("stderr", &self.stderr.as_ref().map(|_| "<pipe>"))
            .finish()
    }
}

impl helper_sealed::Process for HelperChild {}
impl HelperProcess for HelperChild {
    fn binding(&self) -> &SpawnBinding {
        &self.binding
    }

    fn poll_fds(&self) -> HelperPollFds {
        HelperPollFds {
            stdin: self.stdin.as_ref().map(AsRawFd::as_raw_fd),
            stdout: self.stdout.as_ref().map(AsRawFd::as_raw_fd),
            stderr: self.stderr.as_ref().map(AsRawFd::as_raw_fd),
            pidfd: self.managed.pidfd(),
        }
    }

    fn write_stdin(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stdin closed"))?;
        loop {
            match stdin.write(bytes) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }

    fn close_stdin(&mut self) {
        self.stdin.take();
    }

    fn take_stdout(&mut self) -> Result<Box<dyn Read + Send>, UsbError> {
        self.stdout
            .take()
            .map(|stdout| Box::new(stdout) as Box<dyn Read + Send>)
            .ok_or_else(pipe_error)
    }

    fn restore_stdout(&mut self, _stdout: Box<dyn Read + Send>) -> Result<(), UsbError> {
        Err(UsbError::new(
            UsbErrorKind::InvalidTransition,
            "a handed-over helper stdout stream cannot be restored",
        ))
    }

    fn signal_leader(&mut self, signal: i32) -> Result<(), UsbError> {
        self.managed.signal_leader(signal)
    }

    fn signal_group(&mut self, signal: i32) -> Result<(), UsbError> {
        self.managed.signal_group(signal)
    }

    fn reap_nonblocking(&mut self) -> Result<Option<i32>, UsbError> {
        self.managed.reap_nonblocking()
    }

    fn handoff_unreaped(&mut self) -> Result<(), UsbError> {
        self.managed.handoff()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BootIdentityValue, BusId, CredentialScope, DescriptorEvidence, DeviceIncarnation,
        KernelObjectIdentity, LeaseKey, OpId, OperationId, SudoBroker, UsbId, VirtualClock,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn ticket(local: bool) -> AttemptTicket {
        let mut broker = SudoBroker::new(VirtualClock::default());
        let scope = if local {
            CredentialScope::Local {
                effective_user: "test".into(),
            }
        } else {
            CredentialScope::Remote {
                profile: "p".into(),
                destination: "host".into(),
                host_user: "u".into(),
            }
        };
        broker
            .challenge(
                scope,
                OpId {
                    owner: LeaseKey {
                        instance: "test".into(),
                        destination: "local".into(),
                        generation: 1,
                        operation: OperationId(1),
                        incarnation: DeviceIncarnation {
                            boot: BootIdentityValue::Known("boot".into()),
                            topology_path: "1-2".into(),
                            busid: BusId::parse("1-2").unwrap(),
                            busnum: 1,
                            devnum: 2,
                            id: UsbId::parse("1234:5678").unwrap(),
                            serial: None,
                            serial_truncated: false,
                            descriptors: DescriptorEvidence {
                                bcd_device: 1,
                                device_class: 0,
                                configuration_count: 1,
                            },
                            kernel_object: KernelObjectIdentity {
                                device: 1,
                                inode: 2,
                            },
                        },
                    },
                    sequence: 1,
                },
            )
            .ticket()
            .clone()
    }

    #[test]
    fn test_spawner_uses_the_callers_launch_clock() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let sudo = root.join("sudo");
        let helper = root.join("helper");
        script(&sudo, "#!/bin/sh\nexit 0\n");
        script(&helper, "#!/bin/sh\nexit 0\n");
        let clock = VirtualClock::default();
        let spawner = LinuxHelperSpawner::for_test(
            sudo,
            helper,
            SudoMode::NonInteractive,
            &fixture,
            std::sync::Arc::new(clock.clone()),
        );
        clock.advance(std::time::Duration::from_secs(7));
        assert_eq!(spawner.clock.now(), clock.now());
        assert_eq!(spawner.process_context.clock.now(), clock.now());
    }

    #[test]
    fn launcher_reap_transition_revokes_all_later_signalling() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let sudo = root.as_path().join("sudo");
        let helper = root.as_path().join("helper");
        script(&sudo, "#!/bin/sh\nexit 0\n");
        script(&helper, "#!/bin/sh\nexit 0\n");
        let context = fixture.intercepted_signal_context();
        let oracle = context.oracle.clone();
        let admission = SpawnAdmission::with_context(&context).unwrap();
        let mut child = launch_with_admission(
            &sudo,
            &helper,
            &ticket(true),
            HelperRole::Export,
            SudoMode::NonInteractive,
            admission,
            context.clock.as_ref(),
        )
        .unwrap();
        fixture.wait_until("launcher fixture did not exit", || {
            child.reap_nonblocking().unwrap().is_some()
        });
        child.signal_leader(libc::SIGKILL).unwrap();
        child.signal_group(libc::SIGKILL).unwrap();
        let trace = oracle.lock().unwrap();
        let reap = trace
            .iter()
            .position(|event| matches!(event, super::super::process::LifecycleEvent::Reap(_)))
            .unwrap();
        assert!(trace[reap + 1..]
            .iter()
            .all(|event| !matches!(event, super::super::process::LifecycleEvent::Signal(_))));
    }

    #[test]
    fn launcher_uses_exact_argv_new_session_and_no_tty() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let source = root.as_path().join("sudo.rs");
        let sudo = root.as_path().join("sudo");
        let helper = root.as_path().join("helper");
        let capture = root.as_path().join("capture");
        fs::write(&helper, b"").unwrap();
        fs::write(
            &source,
            format!(
                r#"
use std::io::Write as _;
unsafe extern "C" {{ fn getsid(pid: i32) -> i32; fn getpid() -> i32; fn isatty(fd: i32) -> i32; }}
fn main() {{
    let args = std::env::args().skip(1).collect::<Vec<_>>().join("|");
    let record = format!("{{}}\npid={{}} sid={{}} tty={{}}{{}}{{}}\n", args, unsafe {{ getpid() }}, unsafe {{ getsid(0) }}, unsafe {{ isatty(0) }}, unsafe {{ isatty(1) }}, unsafe {{ isatty(2) }});
    std::fs::File::create({capture:?}).unwrap().write_all(record.as_bytes()).unwrap();
}}
"#
            ),
        )
        .unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        assert!(fixture
            .command_status(Command::new(rustc).arg(&source).arg("-o").arg(&sudo))
            .unwrap()
            .success());
        let context = fixture.context();
        let admission = SpawnAdmission::with_context(&context).unwrap();
        let mut child = launch_with_admission(
            &sudo,
            &helper,
            &ticket(true),
            HelperRole::Export,
            SudoMode::PasswordStdin,
            admission,
            context.clock.as_ref(),
        )
        .unwrap();
        fixture.wait_until("launcher fixture did not exit", || {
            child.reap_nonblocking().unwrap().is_some()
        });
        let record = fs::read_to_string(capture).unwrap();
        let mut lines = record.lines();
        assert_eq!(
            lines.next().unwrap(),
            format!(
                "-S|-p|[robotou-usb-sudo-v1]|--|{}|__usb-helper|export",
                helper.display()
            )
        );
        let identity = lines.next().unwrap();
        let fields = identity.split_whitespace().collect::<Vec<_>>();
        assert_eq!(fields.len(), 3);
        assert_eq!(
            fields[0].strip_prefix("pid="),
            fields[1].strip_prefix("sid=")
        );
        assert_eq!(fields[2], "tty=000");
    }

    #[test]
    fn local_spawner_refuses_remote_before_spawn() {
        let fixture = super::super::process::ProcessFixture::new();
        let root = fixture.tempdir();
        let marker = root.as_path().join("spawned");
        let sudo = root.as_path().join("sudo");
        let helper = root.as_path().join("helper");
        script(
            &sudo,
            &format!("#!/bin/sh\nprintf x > '{}'\n", marker.display()),
        );
        script(&helper, "#!/bin/sh\nexit 0\n");
        let spawner = LinuxHelperSpawner::for_test(
            sudo,
            helper.clone(),
            SudoMode::NonInteractive,
            &fixture,
            std::sync::Arc::new(RealClock::default()),
        );
        assert_eq!(spawner.helper_path().unwrap(), helper);
        let error = spawner
            .spawn(&ticket(false), HelperRole::Export)
            .err()
            .unwrap();
        assert_eq!(error.kind, UsbErrorKind::Endpoint);
        assert!(!marker.exists());
    }
}

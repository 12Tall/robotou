//! Programs a client starts on the server's machine (`Spawn`, M8-4): with pipes, in a process
//! group of their own on Unix (a job object on Windows) so that stopping one stops what it
//! started too.

use std::collections::BTreeMap;
use std::io;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};

use crate::proto::Signal;

/// A program started for a client.
pub struct Proc {
    child: Mutex<Child>,
    pid: u32,
    #[cfg(windows)]
    job: Option<Job>,
}

/// A job object holding a program and what it starts; ending it ends them all, and so does
/// closing it.
#[cfg(windows)]
struct Job(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: a job handle may be used and closed from any thread.
#[cfg(windows)]
unsafe impl Send for Job {}
#[cfg(windows)]
unsafe impl Sync for Job {}

#[cfg(windows)]
impl Job {
    /// A job for `child`; `None` when Windows will not make one (the program still runs).
    fn for_child(child: &Child) -> Option<Job> {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        // SAFETY: plain Win32 calls on a handle made here and the child's own handle.
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return None;
            }
            let job = Job(handle);
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if set == 0 || AssignProcessToJobObject(job.0, child.as_raw_handle().cast()) == 0 {
                return None;
            }
            Some(job)
        }
    }

    fn end(&self) {
        // SAFETY: the handle is open until drop.
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: closed once, here.
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// The pipes of a [`Proc`], each for a thread of its own.
pub struct Pipes {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
}

impl Proc {
    /// Starts `argv` in `cwd` with `env` added.
    pub fn spawn(
        argv: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
    ) -> io::Result<(Proc, Pipes)> {
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "nothing to run"))?;
        let mut command = Command::new(program);
        command
            .args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if !cwd.is_empty() {
            command.current_dir(cwd);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn()?;
        let pipes = Pipes {
            stdin: child.stdin.take().expect("piped stdin"),
            stdout: child.stdout.take().expect("piped stdout"),
            stderr: child.stderr.take().expect("piped stderr"),
        };
        let pid = child.id();
        #[cfg(windows)]
        let job = Job::for_child(&child);
        Ok((
            Proc {
                child: Mutex::new(child),
                pid,
                #[cfg(windows)]
                job,
            },
            pipes,
        ))
    }

    fn child(&self) -> MutexGuard<'_, Child> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stops the program (and, on Unix, its process group) as `signal` says.
    pub fn signal(&self, signal: Signal) {
        #[cfg(unix)]
        {
            let number = match signal {
                Signal::Interrupt => libc::SIGINT,
                Signal::Terminate => libc::SIGTERM,
                Signal::Kill => libc::SIGKILL,
            };
            let group = libc::pid_t::try_from(self.pid).unwrap_or(0);
            if group > 0 {
                // SAFETY: kill takes plain integers; a group that is gone gives ESRCH.
                unsafe {
                    libc::kill(-group, number);
                }
            }
        }
        #[cfg(windows)]
        {
            let _ = (signal, self.pid);
            match &self.job {
                Some(job) => job.end(),
                None => {
                    let _ = self.child().kill();
                }
            }
        }
    }

    /// How the program ended, if it has.
    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        self.child().try_wait()
    }

    /// Waits for the program to end.
    pub fn wait(&self) -> io::Result<ExitStatus> {
        // Polled, so a signal from another thread can take the lock meanwhile.
        loop {
            if let Some(status) = self.child().try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// How an ended program is told to the client: its exit code, or what stopped it.
pub fn ending(status: ExitStatus) -> (Option<u32>, Option<String>) {
    if let Some(code) = status.code() {
        // Windows codes are unsigned; negative ones do not happen on Unix.
        return (Some(code as u32), None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return (None, Some(format!("stopped by signal {signal}")));
        }
    }
    (None, Some("ended without a code".into()))
}

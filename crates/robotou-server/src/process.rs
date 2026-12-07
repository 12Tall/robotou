//! Programs a client starts on the server's machine (`Spawn`, M8-4): with pipes, in a process
//! group of their own on Unix (a job object on Windows) so that stopping one stops what it
//! started too.

use std::collections::BTreeMap;
use std::io;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::proto::{Environment, Signal};

/// What a program and what it started use, all together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Processor time used so far, in milliseconds (user and system).
    pub cpu_ms: u64,
    /// Memory in use now (resident set / working set), in bytes.
    pub memory: u64,
}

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

    /// The job's processor time, and the working sets of the processes in it now.
    fn usage(&self) -> Option<Usage> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList,
            QueryInformationJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        };
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        /// `JOBOBJECT_BASIC_PROCESS_ID_LIST` with room for 256 processes.
        #[repr(C)]
        struct Ids {
            assigned: u32,
            listed: u32,
            ids: [usize; 256],
        }
        // SAFETY: plain Win32 calls into buffers of the sizes given; the process handles opened
        // here are closed here.
        unsafe {
            let mut times: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            let got = QueryInformationJobObject(
                self.0,
                JobObjectBasicAccountingInformation,
                (&raw mut times).cast(),
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            );
            if got == 0 {
                return None;
            }
            // Hundreds of nanoseconds.
            let cpu = (times.TotalUserTime + times.TotalKernelTime).max(0) as u64;
            let mut ids: Ids = std::mem::zeroed();
            // Too many processes for the list gives an error but fills what fits.
            QueryInformationJobObject(
                self.0,
                JobObjectBasicProcessIdList,
                (&raw mut ids).cast(),
                std::mem::size_of::<Ids>() as u32,
                std::ptr::null_mut(),
            );
            let mut memory = 0u64;
            let listed = (ids.listed as usize).min(ids.ids.len());
            for &pid in &ids.ids[..listed] {
                let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
                if process.is_null() {
                    continue;
                }
                let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
                let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
                counters.cb = size;
                if K32GetProcessMemoryInfo(process, &raw mut counters, size) != 0 {
                    memory += counters.WorkingSetSize as u64;
                }
                CloseHandle(process);
            }
            Some(Usage {
                cpu_ms: cpu / 10_000,
                memory,
            })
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
    /// Starts `argv` in `cwd` with `env` added to `environment`, or to this process's.
    pub fn spawn(
        argv: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
        environment: Option<&Environment>,
    ) -> io::Result<(Proc, Pipes)> {
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "nothing to run"))?;
        let mut command = Command::new(program);
        if let Some(whole) = environment {
            command.env_clear().envs(&whole.0);
        }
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

    /// What the program and what it started use now: on Linux the processes of its group, on
    /// Windows those of its job object. `None` elsewhere, or when it cannot be read.
    pub fn usage(&self) -> Option<Usage> {
        #[cfg(target_os = "linux")]
        {
            group_usage(self.pid)
        }
        #[cfg(windows)]
        {
            self.job.as_ref().and_then(Job::usage)
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            None
        }
    }

    /// How the program ended, if it has.
    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        self.child().try_wait()
    }

    /// Waits for the program to end.
    pub fn wait(&self) -> io::Result<ExitStatus> {
        // Polled, so a signal from another thread can take the lock meanwhile. Often at first: it is
        // called when the program has closed its output, and most end right then.
        let mut pause = std::time::Duration::from_millis(1);
        loop {
            if let Some(status) = self.child().try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(std::time::Duration::from_millis(20));
        }
    }
}

/// The processes of the group `group` together, from `/proc`.
#[cfg(target_os = "linux")]
fn group_usage(group: u32) -> Option<Usage> {
    // SAFETY: sysconf only reads.
    let (ticks, page) = unsafe {
        (
            libc::sysconf(libc::_SC_CLK_TCK),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    let (ticks, page) = (u64::try_from(ticks).ok()?.max(1), u64::try_from(page).ok()?);
    let mut usage = Usage::default();
    let mut found = false;
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(fields) = stat_fields(&stat) else {
            continue;
        };
        if fields.group != group {
            continue;
        }
        found = true;
        usage.cpu_ms += (fields.utime + fields.stime) * 1000 / ticks;
        usage.memory += fields.rss * page;
    }
    found.then_some(usage)
}

/// What [`group_usage`] reads of a `/proc/<pid>/stat` line.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq, Eq)]
struct StatFields {
    group: u32,
    utime: u64,
    stime: u64,
    /// In pages.
    rss: u64,
}

/// Reads a `/proc/<pid>/stat` line; the command name, in parentheses, may hold anything.
#[cfg(any(target_os = "linux", test))]
fn stat_fields(stat: &str) -> Option<StatFields> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After the name: state ppid pgrp … utime (11) stime (12) … rss (21).
    Some(StatFields {
        group: fields.get(2)?.parse().ok()?,
        utime: fields.get(11)?.parse().ok()?,
        stime: fields.get(12)?.parse().ok()?,
        rss: fields.get(21)?.parse().ok()?,
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stat_line_is_read_past_a_name_with_spaces_and_parentheses() {
        let line = "4242 (my (odd) prog) S 1 4240 4240 0 -1 4194560 120 0 0 0 250 75 0 0 20 0 1 0 \
                    12345 104857600 2560 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 3";
        assert_eq!(
            stat_fields(line),
            Some(StatFields {
                group: 4240,
                utime: 250,
                stime: 75,
                rss: 2560,
            })
        );
        assert_eq!(stat_fields("garbage"), None);
    }

    /// A program that burns processor time in a child: its group's use counts the child's.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_programs_usage_counts_what_it_started() {
        let argv = ["sh", "-c", "sh -c 'while :; do :; done' & sleep 10"].map(String::from);
        let (proc, _pipes) = Proc::spawn(&argv, "", &BTreeMap::new(), None).unwrap();
        let since = std::time::Instant::now();
        let usage = loop {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let usage = proc.usage().expect("usage on Linux");
            if usage.cpu_ms >= 200 || since.elapsed() >= std::time::Duration::from_secs(5) {
                break usage;
            }
        };
        proc.signal(Signal::Kill);
        let _ = proc.wait();
        assert!(usage.cpu_ms >= 200, "{usage:?}");
        assert!(usage.memory > 0, "{usage:?}");
    }
}

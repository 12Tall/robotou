//! Programs a client starts on the server's machine (`Spawn`, M8-4): with pipes, in a process
//! group of their own on Unix (a job object on Windows) so that stopping one stops what it
//! started too.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, ExitStatus};
#[cfg(not(target_os = "linux"))]
use std::process::{Command, Stdio};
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
    #[cfg(target_os = "linux")]
    scope_unit: Option<String>,
    #[cfg(target_os = "linux")]
    scope_kill_path: Option<PathBuf>,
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
        Self::spawn_in_place(argv, cwd, env, environment, None)
    }

    /// Starts `argv` in `cwd` scoped to the server's `place_dir` (used on Linux to aggregate
    /// resource limits across all workloads of the same server instance).
    pub(crate) fn spawn_in_place(
        argv: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
        environment: Option<&Environment>,
        place_dir: Option<&Path>,
    ) -> io::Result<(Proc, Pipes)> {
        #[cfg(target_os = "linux")]
        {
            let config = crate::resource_guard::GuardConfig::from_env_for_place(place_dir)?;
            Self::spawn_with_guard(argv, cwd, env, environment, &config)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = place_dir;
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
    }

    /// Starts `argv` on Linux with an explicit [`crate::resource_guard::GuardConfig`].
    #[cfg(target_os = "linux")]
    pub(crate) fn spawn_with_guard(
        argv: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
        environment: Option<&Environment>,
        config: &crate::resource_guard::GuardConfig,
    ) -> io::Result<(Proc, Pipes)> {
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "nothing to run"))?;
        let mut prepared =
            crate::resource_guard::prepare_command(program, args, cwd, env, environment, config)?;
        let mut child = prepared.command.spawn()?;
        if let Some(scope_unit) = prepared.scope_unit.as_deref() {
            crate::resource_guard::verify_strict_enforcement(
                &mut child,
                config,
                scope_unit,
                &mut prepared.scope_kill_path,
            )?;
        }
        let pipes = Pipes {
            stdin: child.stdin.take().expect("piped stdin"),
            stdout: child.stdout.take().expect("piped stdout"),
            stderr: child.stderr.take().expect("piped stderr"),
        };
        let pid = child.id();
        Ok((
            Proc {
                child: Mutex::new(child),
                pid,
                scope_unit: prepared.scope_unit,
                scope_kill_path: prepared.scope_kill_path,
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
            #[cfg(target_os = "linux")]
            let kill_path = if matches!(signal, Signal::Kill) {
                self.scope_unit
                    .as_deref()
                    .and_then(|unit| crate::resource_guard::scope_kill_path(self.pid, unit))
                    .or_else(|| self.scope_kill_path.clone())
            } else {
                None
            };
            let group = libc::pid_t::try_from(self.pid).unwrap_or(0);
            if group > 0 {
                // SAFETY: kill takes plain integers; a group that is gone gives ESRCH.
                unsafe {
                    libc::kill(-group, number);
                }
            }
            #[cfg(target_os = "linux")]
            if let Some(path) = kill_path {
                crate::resource_guard::kill_scope_path(&path);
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

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_guard_raises_child_oom_score_adj_and_supports_off_and_strict() {
        use std::io::Read as _;

        use crate::resource_guard::{
            GuardConfig, GuardMode, MemoryLimit, TasksLimit, DEFAULT_NICE, DEFAULT_OOM_SCORE_ADJ,
        };

        let run_stdout = |config: &GuardConfig,
                          argv: &[String],
                          environment: Option<&Environment>|
         -> io::Result<String> {
            let (proc, mut pipes) =
                Proc::spawn_with_guard(argv, "", &BTreeMap::new(), environment, config)?;
            drop(pipes.stdin);
            let mut out = String::new();
            pipes.stdout.read_to_string(&mut out)?;
            let status = proc.wait()?;
            assert!(status.success(), "child failed: {status:?}");
            Ok(out)
        };

        let base = GuardConfig {
            mode: GuardMode::Auto,
            memory: MemoryLimit::Percent(75),
            tasks: TasksLimit::Max(2048),
            slice: "robotou-test.slice".into(),
            oom_score_adj: DEFAULT_OOM_SCORE_ADJ,
            nice: DEFAULT_NICE,
        };
        let probe = ["sh", "-c", "cat /proc/self/oom_score_adj"].map(String::from);
        let oom_auto: i32 = run_stdout(&base, &probe, None)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            oom_auto >= DEFAULT_OOM_SCORE_ADJ,
            "expected oom_score_adj >= {DEFAULT_OOM_SCORE_ADJ}, got {oom_auto}"
        );

        let mut off = base.clone();
        off.mode = GuardMode::Off;
        let parent_oom: i32 = std::fs::read_to_string("/proc/self/oom_score_adj")
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let oom_off: i32 = run_stdout(&off, &probe, None)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(oom_off, parent_oom);

        // Strict mode without user systemd bus variables must fail closed.
        let mut strict = base.clone();
        strict.mode = GuardMode::Strict;
        let minimal_env = Environment(BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]));
        let err = Proc::spawn_with_guard(&probe, "", &BTreeMap::new(), Some(&minimal_env), &strict)
            .err()
            .expect("strict mode must fail without user bus");
        assert!(err.to_string().contains("strict"), "{err}");

        // Missing executable must still return NotFound immediately.
        let missing = ["robotou-definitely-not-installed-program".to_string()];
        let err = Proc::spawn_with_guard(&missing, "", &BTreeMap::new(), None, &base)
            .err()
            .expect("missing program must error");
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");

        // When user systemd with delegated cgroup v2 memory is available (e.g. standard Linux
        // host), verify the child actually lands inside our transient scope with real limits.
        let probe_cg = ["sh", "-c", "cat /proc/self/cgroup"].map(String::from);
        let mut strict_mem = base.clone();
        strict_mem.mode = GuardMode::Strict;
        strict_mem.memory = MemoryLimit::Bytes(256 * 1024 * 1024);
        strict_mem.tasks = TasksLimit::Max(128);
        strict_mem.slice = "robotou-cgtest.slice".into();
        if let Ok(cg_out) = run_stdout(&strict_mem, &probe_cg, None) {
            let rel = crate::resource_guard::parse_cgroup_v2_path(&cg_out)
                .expect("unified cgroup v2 path");
            assert!(
                rel.contains("/robotou.slice/robotou-cgtest.slice/robotou-p")
                    && rel.ends_with(".scope"),
                "unexpected cgroup path: {rel}"
            );

            // Relative PATH entries must resolve against `cwd` even inside systemd-run --scope.
            let temp = tempfile::tempdir().unwrap();
            let bin_dir = temp.path().join("relbin");
            std::fs::create_dir(&bin_dir).unwrap();
            let tool = bin_dir.join("hello-rel");
            std::fs::write(&tool, "#!/bin/sh\nprintf 'ok:%s' \"$1\"\n").unwrap();
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
            let env_rel = BTreeMap::from([("PATH".into(), "relbin".into())]);
            let (proc, mut pipes) = Proc::spawn_with_guard(
                &["hello-rel".into(), "$HOME $$".into()],
                temp.path().to_str().unwrap(),
                &env_rel,
                None,
                &strict_mem,
            )
            .unwrap();
            drop(pipes.stdin);
            let mut out = String::new();
            pipes.stdout.read_to_string(&mut out).unwrap();
            assert!(proc.wait().unwrap().success());
            assert_eq!(out, "ok:$HOME $$");
        }
    }
}

//! Kept jobs (M8-5b): programs that keep running when the connection that started them breaks,
//! when robotou quits and when the server itself is restarted or upgraded.
//!
//! Each job has a folder `<place>/jobs/<id>/` with `job.json` (what it runs and where it stands)
//! and `out` (its output and errors, in the order they came). A **keeper** per job, `robotou
//! server keep <id>` started apart from the server, runs the program, writes `out` and, once
//! the program has ended, its end. The server only reads those files for its clients. `out` is
//! kept to [`OUT_CAP`]: past that its oldest part is dropped and `trimmed` (in `job.json`) says
//! at which position of the whole output the file now starts, so a reader that asks for an
//! earlier position knows output is missing.
//!
//! Stopping a job: the server writes `stop` (the signal's name) in its folder, and the keeper,
//! which looks for it, sends the signal to the program and what it started.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::place::Place;
use crate::proto::{Environment, Signal};

/// Output kept per job, in bytes; past it the oldest part goes.
pub const OUT_CAP: u64 = 16 << 20;
/// What is kept when the output is cut: the newest part, so cutting happens now and then.
const OUT_KEEP: u64 = 12 << 20;
/// Jobs running at once per user.
pub const MAX_RUNNING: usize = 32;
/// How long an ended job is kept.
pub const KEPT_FOR: Duration = Duration::from_secs(7 * 24 * 3600);
/// How often a keeper looks for a stop, and a follower for more output.
const POLL: Duration = Duration::from_millis(50);

/// Where a job stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Its keeper has not started the program yet.
    Starting,
    Running,
    Ended,
    /// Its keeper went without writing an end: the host restarted, or the keeper was killed.
    Lost,
}

/// A job, as `job.json` holds it and `jobs` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInfo {
    pub id: String,
    /// What it is, for people: `cargo test`, `agent: …`.
    pub name: String,
    /// The workspace that started it (its root on the host), so each lists its own.
    pub workspace: String,
    pub argv: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Seconds since 1970.
    pub started: u64,
    pub state: JobState,
    pub code: Option<u32>,
    pub error: Option<String>,
    pub ended: Option<u64>,
    /// The position of the first byte `out` still holds.
    #[serde(default)]
    pub trimmed: u64,
    /// The keeper's process id, while it runs.
    pub keeper: Option<u32>,
    /// Set by [`list`]: the position after the last byte written so far.
    #[serde(default)]
    pub written: u64,
    /// Set by [`list`] for a running job: what it uses, as its keeper last saw (every
    /// [`USAGE_EVERY`]); `None` where that cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::process::Usage>,
}

/// How often a keeper writes down what its job uses.
const USAGE_EVERY: Duration = Duration::from_secs(2);

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn job_dir(place: &Place, id: &str) -> io::Result<PathBuf> {
    // Ids are made here: letters, digits and `-`. Anything else is not a job of ours.
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a job id"));
    }
    Ok(place.jobs_dir().join(id))
}

/// Does `op`, on Windows again for up to a second while it is refused: there a file cannot be opened
/// or replaced in the moment another thread or process replaces or reads it.
fn patiently<T>(op: impl Fn() -> io::Result<T>) -> io::Result<T> {
    const SHARING_VIOLATION: i32 = 32;
    let since = std::time::Instant::now();
    loop {
        match op() {
            Err(e)
                if cfg!(windows)
                    && (e.kind() == io::ErrorKind::PermissionDenied
                        || e.raw_os_error() == Some(SHARING_VIOLATION))
                    && since.elapsed() < Duration::from_secs(1) =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            other => return other,
        }
    }
}

/// Reads a job's `job.json`, with the name given by [`rename`] (kept in `name`, a file only
/// `rename` writes, so a keeper writing the job meanwhile cannot undo it).
fn read_info(dir: &Path) -> io::Result<JobInfo> {
    let text = patiently(|| fs::read(dir.join("job.json")))?;
    let mut info: JobInfo =
        serde_json::from_slice(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if let Ok(name) = fs::read_to_string(dir.join("name")) {
        info.name = name;
    }
    Ok(info)
}

/// Writes a job's `job.json` whole (a new file renamed over the old), so a reader never sees
/// half of it.
fn write_info(dir: &Path, info: &JobInfo) -> io::Result<()> {
    let temp = dir.join("job.json.new");
    fs::write(
        &temp,
        serde_json::to_vec_pretty(info).map_err(io::Error::other)?,
    )?;
    patiently(|| fs::rename(&temp, dir.join("job.json")))
}

/// How a new job is started: as a process of its own (`<exe> server keep`), or (when the
/// server does not know its executable, as in tests) on a thread of the server.
static KEEPER_EXE: OnceLock<PathBuf> = OnceLock::new();

/// Starts keepers as `exe server keep`. The server calls it at start.
pub fn use_keeper(exe: PathBuf) {
    let _ = KEEPER_EXE.set(exe);
}

/// Starts `argv` in `cwd` as a job of `workspace` called `name`: its id. `environment` becomes the
/// keeper's own, which the job inherits, so it is in no file.
pub fn start(
    place: &Place,
    argv: Vec<String>,
    cwd: String,
    env: BTreeMap<String, String>,
    environment: Option<Environment>,
    name: String,
    workspace: String,
) -> io::Result<String> {
    if argv.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "nothing to run",
        ));
    }
    let running = list(place, None)?
        .iter()
        .filter(|j| matches!(j.state, JobState::Starting | JobState::Running))
        .count();
    if running >= MAX_RUNNING {
        return Err(io::Error::other(format!(
            "{MAX_RUNNING} jobs are running already"
        )));
    }
    #[cfg(target_os = "linux")]
    let guard = crate::resource_guard::GuardConfig::from_env_for_place(Some(place.dir()))?;
    let id = new_id();
    let dir = job_dir(place, &id)?;
    fs::create_dir_all(&dir)?;
    fs::File::create(dir.join("out"))?;
    #[cfg(target_os = "linux")]
    {
        let guard_bytes = serde_json::to_vec(&guard).map_err(io::Error::other)?;
        fs::write(dir.join("guard.json"), guard_bytes)?;
    }
    let info = JobInfo {
        id: id.clone(),
        name,
        workspace,
        argv,
        cwd,
        env,
        started: now(),
        state: JobState::Starting,
        code: None,
        error: None,
        ended: None,
        trimmed: 0,
        keeper: None,
        written: 0,
        usage: None,
    };
    write_info(&dir, &info)?;
    match KEEPER_EXE.get() {
        Some(exe) => {
            let args = [
                "server".into(),
                "keep".into(),
                id.clone(),
                "--dir".into(),
                place.dir().to_string_lossy().into_owned(),
            ];
            crate::client::start_apart(exe, &args, environment.as_ref())?;
        }
        None => {
            let place = place.clone();
            let id = id.clone();
            std::thread::spawn(move || keep(&place, &id, environment.as_ref()));
        }
    }
    Ok(id)
}

fn new_id() -> String {
    let mut bytes = [0u8; 3];
    let _ = getrandom::getrandom(&mut bytes);
    format!(
        "{:x}-{:02x}{:02x}{:02x}",
        now(),
        bytes[0],
        bytes[1],
        bytes[2]
    )
}

/// Small read-only job summaries for command-line completion. This never starts a server,
/// checks keepers, reads output, or rewrites stale metadata.
pub fn completion_jobs(place: &Place, limit: usize) -> Vec<(String, String)> {
    let started = std::time::Instant::now();
    let entries = match fs::read_dir(place.jobs_dir()) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut jobs = Vec::new();
    for entry in entries.flatten().take(limit.saturating_mul(4).max(100)) {
        if started.elapsed() >= Duration::from_millis(20) {
            break;
        }
        let path = entry.path().join("job.json");
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > 256 * 1024 {
            continue;
        }
        use std::io::Read as _;
        let Ok(file) = fs::File::open(path) else {
            continue;
        };
        let mut bytes = Vec::new();
        if file.take(256 * 1024 + 1).read_to_end(&mut bytes).is_err() || bytes.len() > 256 * 1024 {
            continue;
        }
        let Ok(info) = serde_json::from_slice::<JobInfo>(&bytes) else {
            continue;
        };
        jobs.push((info.started, info.id, info.name));
        if jobs.len() >= limit {
            break;
        }
    }
    jobs.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    jobs.into_iter().map(|(_, id, name)| (id, name)).collect()
}

/// The jobs (of `workspace`, or all), newest first; ended ones older than [`KEPT_FOR`] are
/// removed on the way, and running ones whose keeper is gone are marked lost.
pub fn list(place: &Place, workspace: Option<&str>) -> io::Result<Vec<JobInfo>> {
    let mut jobs = Vec::new();
    let entries = match fs::read_dir(place.jobs_dir()) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(jobs),
        Err(e) => return Err(e),
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(mut info) = read_info(&dir) else {
            continue;
        };
        if info.state == JobState::Running && !info.keeper.is_some_and(alive) {
            // Read again: it may have ended just now.
            info = read_info(&dir)?;
            if info.state == JobState::Running {
                info.state = JobState::Lost;
                info.error = Some("ended: the host restarted or its keeper was stopped".into());
                info.ended = Some(now());
                info.keeper = None;
                let _ = write_info(&dir, &info);
            }
        }
        let gone = matches!(info.state, JobState::Ended | JobState::Lost)
            && info
                .ended
                .is_some_and(|t| now().saturating_sub(t) > KEPT_FOR.as_secs());
        if gone {
            let _ = fs::remove_dir_all(&dir);
            continue;
        }
        if workspace.is_some_and(|w| w != info.workspace) {
            continue;
        }
        info.written = info.trimmed + fs::metadata(dir.join("out")).map(|m| m.len()).unwrap_or(0);
        info.usage = None;
        if info.state == JobState::Running {
            info.usage = fs::read(dir.join("usage"))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        }
        jobs.push(info);
    }
    jobs.sort_by(|a, b| b.started.cmp(&a.started).then(b.id.cmp(&a.id)));
    Ok(jobs)
}

/// One job.
pub fn get(place: &Place, id: &str) -> io::Result<JobInfo> {
    list(place, None)?
        .into_iter()
        .find(|j| j.id == id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no job {id}")))
}

/// Asks the keeper of job `id` to stop it as `signal` says.
pub fn signal(place: &Place, id: &str, signal: Signal) -> io::Result<()> {
    let info = get(place, id)?;
    if !matches!(info.state, JobState::Starting | JobState::Running) {
        return Ok(());
    }
    let name = serde_json::to_string(&signal).map_err(io::Error::other)?;
    fs::write(job_dir(place, id)?.join("stop"), name.trim_matches('"'))
}

/// Gives job `id` the name `name` (what people see; the command stays).
pub fn rename(place: &Place, id: &str, name: &str) -> io::Result<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a name is needed",
        ));
    }
    let dir = job_dir(place, id)?;
    read_info(&dir)?;
    let temp = dir.join("name.new");
    fs::write(&temp, name)?;
    fs::rename(&temp, dir.join("name"))
}

/// Forgets the ended job `id` (its output too).
pub fn forget(place: &Place, id: &str) -> io::Result<()> {
    let info = get(place, id)?;
    if matches!(info.state, JobState::Starting | JobState::Running) {
        return Err(io::Error::other(format!("job {id} is running")));
    }
    fs::remove_dir_all(job_dir(place, id)?)
}

/// Reads job `id`'s output from position `from`, up to `max` bytes: the bytes, the position
/// they start at (later than `from` when the start was trimmed away), and the job as it stood.
pub fn read(place: &Place, id: &str, from: u64, max: usize) -> io::Result<(Vec<u8>, u64, JobInfo)> {
    let dir = job_dir(place, id)?;
    // `out` may be cut between reading `trimmed` and the file: then read again.
    for _ in 0..5 {
        let info = read_info(&dir)?;
        let mut file = patiently(|| fs::File::open(dir.join("out")))?;
        let start = from.max(info.trimmed);
        file.seek(SeekFrom::Start(start - info.trimmed))?;
        let mut bytes = Vec::new();
        file.take(max as u64).read_to_end(&mut bytes)?;
        if read_info(&dir)?.trimmed == info.trimmed {
            return Ok((bytes, start, info));
        }
    }
    Err(io::Error::other("the output kept being cut"))
}

/// Whether the process `pid` is running.
fn alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 only checks that the process is there.
        let r = unsafe { libc::kill(pid, 0) };
        r == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: plain Win32 calls on a handle opened and closed here.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code) != 0;
            CloseHandle(handle);
            ok && code == STILL_ACTIVE as u32
        }
    }
}

/// The output file of a running job, cut when it grows past [`OUT_CAP`].
struct Out {
    dir: PathBuf,
    file: fs::File,
    len: u64,
}

impl Out {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.len += bytes.len() as u64;
        if self.len > OUT_CAP {
            self.cut()?;
        }
        Ok(())
    }

    /// Keeps the newest [`OUT_KEEP`] bytes, in a new file renamed over the old.
    fn cut(&mut self) -> io::Result<()> {
        let drop = self.len - OUT_KEEP;
        let mut old = fs::File::open(self.dir.join("out"))?;
        old.seek(SeekFrom::Start(drop))?;
        let temp = self.dir.join("out.new");
        let mut new = fs::File::create(&temp)?;
        io::copy(&mut old, &mut new)?;
        let mut info = read_info(&self.dir)?;
        // The position first, so a reader that sees the new file knows where it starts: it
        // checks `trimmed` again after reading.
        info.trimmed += drop;
        patiently(|| fs::rename(&temp, self.dir.join("out")))?;
        write_info(&self.dir, &info)?;
        self.file = fs::OpenOptions::new()
            .append(true)
            .open(self.dir.join("out"))?;
        self.len = OUT_KEEP;
        Ok(())
    }
}

/// The keeper of job `id`: runs it (in `environment`, or this process's), writes its output and its
/// end. Returns when it has ended.
pub fn keep(place: &Place, id: &str, environment: Option<&Environment>) {
    let Ok(dir) = job_dir(place, id) else {
        return;
    };
    let Ok(mut info) = read_info(&dir) else {
        return;
    };
    info.keeper = Some(std::process::id());
    let ended = |mut info: JobInfo, code: Option<u32>, error: Option<String>| {
        // `trimmed` may have moved meanwhile.
        if let Ok(now_info) = read_info(&dir) {
            info.trimmed = now_info.trimmed;
        }
        info.state = JobState::Ended;
        info.code = code;
        info.error = error;
        info.ended = Some(now());
        info.keeper = None;
        let _ = write_info(&dir, &info);
    };
    #[cfg(target_os = "linux")]
    let started = {
        let guard = match fs::read(dir.join("guard.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                crate::resource_guard::GuardConfig::from_env_for_place(Some(place.dir()))
            }
            Err(e) => Err(e),
        };
        guard.and_then(|config| {
            crate::process::Proc::spawn_with_guard(
                &info.argv,
                &info.cwd,
                &info.env,
                environment,
                &config,
            )
        })
    };
    #[cfg(not(target_os = "linux"))]
    let started = crate::process::Proc::spawn_in_place(
        &info.argv,
        &info.cwd,
        &info.env,
        environment,
        Some(place.dir()),
    );
    let (process, pipes) = match started {
        Ok(started) => started,
        Err(e) => {
            let _ = fs::write(dir.join("out"), format!("{}: {e}\n", info.argv[0]));
            return ended(info, None, Some(e.to_string()));
        }
    };
    info.state = JobState::Running;
    if write_info(&dir, &info).is_err() {
        process.signal(Signal::Kill);
        return;
    }
    let crate::process::Pipes {
        stdin,
        stdout,
        stderr,
    } = pipes;
    // Nothing is typed into a job.
    drop(stdin);
    let out = match fs::OpenOptions::new().append(true).open(dir.join("out")) {
        Ok(file) => Arc::new(Mutex::new(Out {
            dir: dir.clone(),
            file,
            len: 0,
        })),
        Err(_) => {
            process.signal(Signal::Kill);
            return;
        }
    };
    let copy = |mut from: Box<dyn Read + Send>| {
        let out = Arc::clone(&out);
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                match from.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        let mut out = out.lock().unwrap_or_else(|e| e.into_inner());
                        if out.write(&buf[..n]).is_err() {
                            return;
                        }
                    }
                }
            }
        })
    };
    let readers = [copy(Box::new(stdout)), copy(Box::new(stderr))];
    let mut sampled: Option<std::time::Instant> = None;
    let status = loop {
        if sampled.is_none_or(|at| at.elapsed() >= USAGE_EVERY) {
            sampled = Some(std::time::Instant::now());
            if let Some(usage) = process.usage() {
                let temp = dir.join("usage.new");
                if serde_json::to_vec(&usage)
                    .ok()
                    .is_some_and(|bytes| fs::write(&temp, bytes).is_ok())
                {
                    let _ = fs::rename(&temp, dir.join("usage"));
                }
            }
        }
        if let Ok(name) = fs::read_to_string(dir.join("stop")) {
            let _ = fs::remove_file(dir.join("stop"));
            if let Ok(signal) = serde_json::from_value::<Signal>(name.trim().into()) {
                process.signal(signal);
            }
        }
        match process.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => std::thread::sleep(POLL),
            Err(e) => break Err(e),
        }
    };
    // What it started may still hold its output open: wait a little for the rest, not for
    // them.
    let since = std::time::Instant::now();
    for reader in readers {
        while !reader.is_finished() && since.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(POLL);
        }
    }
    let (code, error) = match status {
        Ok(status) => crate::process::ending(status),
        Err(e) => (None, Some(e.to_string())),
    };
    ended(info, code, error);
}

/// Follows job `id` from `from`: calls `send` with each piece of output and its position, as
/// it comes when `follow`, and returns the job as it ended (or, without `follow`, as it stands
/// once what was written is sent). Stops early, with an error, when `send` fails.
pub fn follow(
    place: &Place,
    id: &str,
    from: u64,
    follow: bool,
    mut send: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<JobInfo> {
    let mut at = from;
    loop {
        let (bytes, start, info) = read(place, id, at, 64 * 1024)?;
        if !bytes.is_empty() {
            send(&bytes)?;
            at = start + bytes.len() as u64;
            continue;
        }
        at = start;
        let done = matches!(info.state, JobState::Ended | JobState::Lost);
        if done || !follow {
            // Ended: read once more, for output written just before the end.
            let (bytes, start, _) = read(place, id, at, usize::MAX)?;
            if !bytes.is_empty() {
                send(&bytes)?;
                at = start + bytes.len() as u64;
                continue;
            }
            return get(place, id);
        }
        if info.state == JobState::Running && !info.keeper.is_some_and(alive) {
            // Marked lost by `list`, then reported above.
            let _ = list(place, None);
            continue;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_jobs_record_is_read_while_it_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let info: JobInfo = serde_json::from_value(serde_json::json!({
            "id": "a-b", "name": "n", "workspace": "/w", "argv": ["x"], "cwd": "/", "env": {},
            "started": 1, "state": "running", "code": null, "error": null, "ended": null,
            "trimmed": 0, "keeper": 1, "written": 0, "usage": null
        }))
        .unwrap();
        write_info(dir.path(), &info).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        read_info(dir.path()).expect("read");
                    }
                });
            }
            let written = (0..500).try_for_each(|_| write_info(dir.path(), &info));
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            written.expect("written");
        });
    }
}

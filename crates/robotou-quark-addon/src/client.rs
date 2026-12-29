//! A single local quarkpan worker serves all workspaces, overlays and plugins.
//! Calls are serialized, bounded and never retried after uncertain writes.
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
const MAX_COPY: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Local,
    WebSetup,
    WebLogin,
    WebRequest,
    Protocol,
    Changed,
    Exists,
    Limit,
    Interrupted,
}
use Failure as Error;
type Result<T> = std::result::Result<T, Failure>;

fn check(stop: &AtomicBool, end: Instant) -> Result<()> {
    if stop.load(Ordering::Acquire) || Instant::now() >= end {
        Err(Error::Interrupted)
    } else {
        Ok(())
    }
}

// The bundled modules come from yapp/quark-webapi. No executable files
// are loaded from the workspace, user configuration or SSH host.
fn install(work: &Path) -> Result<()> {
    let package = work.join("quarkpan");
    std::fs::create_dir(&package).map_err(|_| Error::Local)?;
    macro_rules! modules {
        ($($file:literal),*) => { $(
            std::fs::write(package.join($file),include_bytes!(concat!("../python/quarkpan/",$file))).map_err(|_|Error::Local)?;
        )* };
    }
    modules!(
        "__init__.py",
        "auth.py",
        "client.py",
        "download.py",
        "errors.py",
        "names.py",
        "session.py",
        "upload.py"
    );
    Ok(())
}

use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};

const MAX_METADATA: u64 = 16 * 1024 * 1024;
const IDLE: Duration = Duration::from_secs(300);
const UPLOAD_IDLE: Duration = Duration::from_secs(90);
type Progress = Arc<dyn Fn(u64, u64) + Send + Sync>;
const POLL: Duration = Duration::from_millis(40);
static SESSION: Mutex<Option<Client>> = Mutex::new(None);

#[derive(Clone)]
pub struct Client {
    jobs: mpsc::SyncSender<Option<Job>>,
    progress: Option<Progress>,
    disabled: Arc<AtomicBool>,
    session_available: Arc<AtomicBool>,
    // Keep requests made during a scan from running on a different account.
    signing_in: Arc<Mutex<usize>>,
}

struct Login {
    show: Box<dyn Fn(&str) -> bool + Send>,
    accept: Box<dyn Fn() -> bool + Send>,
}

fn scan_url(raw: &str) -> bool {
    raw.len() <= 2048
        && url::Url::parse(raw).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some("su.quark.cn")
                && url.path() == "/4_eMHBJ"
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
                && url
                    .query_pairs()
                    .any(|(k, v)| k == "token" && !v.is_empty())
        })
}

struct Job {
    progress: Option<Progress>,
    login: Option<Login>,
    request: Value,
    cancelled: Arc<AtomicBool>,
    end: Instant,
    reply: mpsc::Sender<Result<Value>>,
}

struct Process {
    child: Child,
    responses: mpsc::Receiver<Value>,
    _work: tempfile::TempDir,
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Process {
    fn start(root: &Path, python: &Path) -> Result<Self> {
        let work = tempfile::Builder::new()
            .prefix("robotou-quark-")
            .tempdir()
            .map_err(|_| Error::Local)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(work.path(), std::fs::Permissions::from_mode(0o700))
                .map_err(|_| Error::Local)?;
        }
        install(work.path())?;
        let mut child = Command::new(python)
            .args(["-I", "-B", "-u", "-c", include_str!("../python/worker.py")])
            .arg(root)
            .arg(MAX_COPY.to_string())
            .arg(MAX_METADATA.to_string())
            .current_dir(work.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| Error::WebSetup)?;
        let stdout = child.stdout.take().ok_or(Error::Local)?;
        let (send, responses) = mpsc::sync_channel(1);
        let process = Self {
            child,
            responses,
            _work: work,
        };
        std::thread::Builder::new()
            .name("quark-response".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut data = Vec::new();
                    if reader
                        .by_ref()
                        .take(MAX_METADATA + 32)
                        .read_until(b'\n', &mut data)
                        .is_err()
                        || data.last() != Some(&b'\n')
                    {
                        break;
                    }
                    let Ok(value) = serde_json::from_slice(&data) else {
                        break;
                    };
                    if send.send(value).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| Error::Local)?;
        Ok(process)
    }

    fn exchange(&mut self, job: &Job, disabled: &AtomicBool) -> Result<Value> {
        let request = &job.request;
        let stop = &job.cancelled;
        // A hung upload must not monopolize the shared process until the
        // entire operation deadline. Only forward progress extends this lease.
        let upload = request["op"] == "upload";
        let mut end = if upload {
            job.end.min(Instant::now() + UPLOAD_IDLE)
        } else {
            job.end
        };
        let mut sent = 0;
        check(disabled, end)?;
        check(stop, end)?;
        let input = self.child.stdin.as_mut().ok_or(Error::WebRequest)?;
        let mut shown = false;
        let mut accepted = false;
        writeln!(input, "{request}").map_err(|_| Error::WebRequest)?;
        loop {
            check(stop, end)?;
            check(disabled, end)?;
            match self.responses.recv_timeout(POLL) {
                Ok(value) if value.get("progress").is_some() => {
                    let [done, total]: [u64; 2] = serde_json::from_value(value["progress"].clone())
                        .map_err(|_| Error::Protocol)?;
                    if !upload || done > total || total > MAX_COPY {
                        return Err(Error::Protocol);
                    }
                    if done > sent {
                        sent = done;
                        end = job.end.min(Instant::now() + UPLOAD_IDLE);
                        if let Some(report) = &job.progress {
                            report(done, total);
                        }
                    }
                }
                Ok(value) if value.get("qr").is_some() => {
                    let login = job.login.as_ref().ok_or(Error::Protocol)?;
                    let url = value["qr"]
                        .as_str()
                        .filter(|v| scan_url(v))
                        .ok_or(Error::Protocol)?;
                    if accepted {
                        return Err(Error::Protocol);
                    }
                    shown = true;
                    if !(login.show)(url) {
                        return Err(Error::Interrupted);
                    }
                }
                Ok(value) if value["approved"] == true => {
                    let login = job.login.as_ref().ok_or(Error::Protocol)?;
                    if !shown || accepted {
                        return Err(Error::Protocol);
                    }
                    if !(login.accept)() {
                        return Err(Error::Interrupted);
                    }
                    check(stop, end)?;
                    check(disabled, end)?;
                    accepted = true;
                    writeln!(input, "accept").map_err(|_| Error::WebRequest)?;
                }
                Ok(value) if job.login.is_some() && !accepted && value.get("ok").is_some() => {
                    return Err(Error::Protocol)
                }
                Ok(value) => return Ok(value),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(_) => return Err(Error::WebSetup),
            }
        }
    }
}

pub(crate) fn start(root: PathBuf) -> Result<()> {
    let mut slot = SESSION.lock().map_err(|_| Error::Local)?;
    if slot.is_none() {
        let python = if Path::new("/usr/bin/python3").is_file() {
            "/usr/bin/python3"
        } else {
            "python3"
        };
        *slot = Some(Client::worker(root, python.into(), IDLE)?);
    }
    Ok(())
}
pub(crate) fn shutdown() {
    if let Ok(mut slot) = SESSION.lock() {
        if let Some(client) = slot.take() {
            client.stop();
        }
    }
}

impl Client {
    /// A saved session can be tried. The provider still validates every request.
    pub fn session_available(&self) -> bool {
        !self.disabled.load(Ordering::Acquire) && self.session_available.load(Ordering::Acquire)
    }

    fn stop(&self) {
        self.disabled.store(true, Ordering::Release);
        let _ = self.jobs.try_send(None);
    }

    pub fn local() -> Result<Self> {
        SESSION
            .lock()
            .map_err(|_| Error::Local)?
            .clone()
            .ok_or(Error::Local)
    }

    fn worker(root: PathBuf, python: PathBuf, idle: Duration) -> Result<Self> {
        let disabled = Arc::new(AtomicBool::new(false));
        let stopped = disabled.clone();
        let session_available = Arc::new(AtomicBool::new(root.join("session.json").is_file()));
        let available = session_available.clone();
        let (send, jobs) = mpsc::sync_channel::<Option<Job>>(16);
        std::thread::Builder::new()
            .name("quark-webapi".into())
            .spawn(move || {
                let mut process = None;
                let mut expired = !available.load(Ordering::Acquire);
                let mut ping_after = idle;
                while !stopped.load(Ordering::Acquire) {
                    let job = match jobs.recv_timeout(ping_after) {
                        Ok(Some(job)) => job,
                        Ok(None) => break,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(_) if expired => continue,
                        Err(_) => Job {
                            login: None,
                            progress: None,
                            request: json!({"op":"ping"}),
                            cancelled: Arc::default(),
                            end: Instant::now() + Duration::from_secs(45),
                            reply: mpsc::channel().0,
                        },
                    };
                    let ping = job.request["op"] == "ping";
                    let result = (|| {
                        check(&job.cancelled, job.end)?;
                        if process.is_none() {
                            process = Some(Process::start(&root, &python)?);
                        }
                        let response = process.as_mut().unwrap().exchange(&job, &stopped);
                        let mut response = response.inspect_err(|_| process = None)?;
                        match response["error"].as_u64() {
                            Some(3) => Err(Error::WebLogin),
                            Some(4) => Err(Error::Limit),
                            Some(5) => Err(Error::Changed),
                            Some(6) => Err(Error::Protocol),
                            Some(7) => Err(Error::Exists),
                            Some(_) => Err(Error::WebRequest),
                            None if response.get("ok").is_some() => Ok(response["ok"].take()),
                            None => Err(Error::Protocol),
                        }
                    })();
                    expired = matches!(result, Err(Error::WebLogin | Error::WebSetup));
                    if expired || result.is_ok() {
                        available.store(!expired, Ordering::Release);
                    }
                    ping_after = if ping && result.is_err() {
                        (ping_after * 2).min(Duration::from_secs(1800))
                    } else {
                        idle
                    };
                    let _ = job.reply.send(result);
                }
            })
            .map_err(|_| Error::Local)?;
        Ok(Self {
            jobs: send,
            progress: None,
            session_available,
            disabled,
            signing_in: Arc::default(),
        })
    }

    /// Reports bytes sent on this handle only. The callback must not block.
    pub fn with_upload_progress(
        mut self,
        report: impl Fn(u64, u64) + Send + Sync + 'static,
    ) -> Self {
        self.progress = Some(Arc::new(report));
        self
    }

    pub fn login(
        &self,
        stop: &AtomicBool,
        show: impl Fn(&str) -> bool + Send + 'static,
        accept: impl Fn() -> bool + Send + 'static,
    ) -> Result<()> {
        *self.signing_in.lock().map_err(|_| Error::Local)? += 1;
        let callbacks = Login {
            show: Box::new(show),
            accept: Box::new(accept),
        };
        let result = self
            .send(
                json!({"op":"login"}),
                stop,
                Instant::now() + Duration::from_secs(320),
                Some(callbacks),
            )
            .map(|_| ());
        *self.signing_in.lock().map_err(|_| Error::Local)? -= 1;
        result
    }

    pub fn call(&self, request: Value, stop: &AtomicBool, end: Instant) -> Result<Value> {
        if !matches!(
            request["op"].as_str(),
            Some("list" | "get" | "upload" | "move" | "rename" | "mkdir")
        ) {
            return Err(Error::Protocol);
        }
        self.send(request, stop, end, None)
    }

    fn send(
        &self,
        request: Value,
        stop: &AtomicBool,
        end: Instant,
        login: Option<Login>,
    ) -> Result<Value> {
        check(&self.disabled, end)?;
        check(stop, end)?;
        let (reply, rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let active = self.signing_in.lock().map_err(|_| Error::Local)?;
        if login.is_none() && *active > 0 {
            return Err(Error::WebLogin);
        }
        self.jobs
            .try_send(Some(Job {
                login,
                request,
                progress: self.progress.clone(),
                cancelled: cancelled.clone(),
                end,
                reply,
            }))
            .map_err(|_| Error::WebRequest)?;
        drop(active);
        loop {
            if let Err(err) = check(stop, end).and_then(|_| check(&self.disabled, end)) {
                cancelled.store(true, Ordering::Release);
                return Err(err);
            }
            match rx.recv_timeout(POLL) {
                Ok(value) => return value,
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(_) => return Err(Error::WebRequest),
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests;

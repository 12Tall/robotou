//! A single local quarkpan worker serves all workspaces, overlays and plugins.
//! Calls are serialized, bounded and never retried after uncertain writes.
use super::*;
use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};

const MAX_METADATA: u64 = 16 * 1024 * 1024;
const IDLE: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_millis(40);
static SESSION: Mutex<Option<WebApi>> = Mutex::new(None);

#[derive(Clone)]
pub(super) struct WebApi(mpsc::SyncSender<Job>);

struct Job {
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
        let work = private_dir()?;
        let mut child = Command::new(python)
            .args(["-I", "-B", "-u", "-c", include_str!("webapi.py")])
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

    fn exchange(&mut self, request: &Value, stop: &AtomicBool, end: Instant) -> Result<Value> {
        check(stop, end)?;
        let input = self.child.stdin.as_mut().ok_or(Error::WebRequest)?;
        writeln!(input, "{request}").map_err(|_| Error::WebRequest)?;
        loop {
            check(stop, end)?;
            match self.responses.recv_timeout(POLL) {
                Ok(value) => return Ok(value),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(_) => return Err(Error::WebSetup),
            }
        }
    }
}

pub(in crate::quark) fn configure(enabled: bool) {
    let Ok(mut slot) = SESSION.lock() else { return };
    if !enabled {
        *slot = None;
    } else if slot.is_none() {
        *slot = WebApi::start().ok();
    }
}

impl WebApi {
    pub(super) fn local() -> Result<Self> {
        SESSION
            .lock()
            .map_err(|_| Error::Local)?
            .clone()
            .ok_or(Error::WebSetup)
    }

    fn start() -> Result<Self> {
        let root = std::env::var_os("ROBOTOU_QUARK_WEBAPI")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.join("quarkpan/__init__.py").is_file())
            .ok_or(Error::WebSetup)?;
        let python = match std::env::var_os("ROBOTOU_QUARK_PYTHON").map(PathBuf::from) {
            Some(path) if path.is_absolute() => path,
            Some(_) => return Err(Error::WebSetup),
            None => "python3".into(),
        };
        Self::worker(root, python, IDLE)
    }

    fn worker(root: PathBuf, python: PathBuf, idle: Duration) -> Result<Self> {
        let (send, jobs) = mpsc::sync_channel::<Job>(16);
        std::thread::Builder::new()
            .name("quark-webapi".into())
            .spawn(move || {
                let mut process = None;
                let mut expired = false;
                let mut ping_after = idle;
                loop {
                    let job = match jobs.recv_timeout(ping_after) {
                        Ok(job) => job,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(_) if expired => continue,
                        Err(_) => Job {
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
                        let response = process.as_mut().unwrap().exchange(
                            &job.request,
                            &job.cancelled,
                            job.end,
                        );
                        let mut response = response.inspect_err(|_| process = None)?;
                        match response["error"].as_u64() {
                            Some(3) => Err(Error::WebLogin),
                            Some(4) => Err(Error::Limit),
                            Some(5) => Err(Error::Changed),
                            Some(6) => Err(Error::Protocol),
                            Some(_) => Err(Error::WebRequest),
                            None if response.get("ok").is_some() => Ok(response["ok"].take()),
                            None => Err(Error::Protocol),
                        }
                    })();
                    expired = matches!(result, Err(Error::WebLogin | Error::WebSetup));
                    ping_after = if ping && result.is_err() {
                        (ping_after * 2).min(Duration::from_secs(1800))
                    } else {
                        idle
                    };
                    let _ = job.reply.send(result);
                }
            })
            .map_err(|_| Error::Local)?;
        Ok(Self(send))
    }

    fn call(&self, request: Value, stop: &AtomicBool, end: Instant) -> Result<Value> {
        check(stop, end)?;
        let (reply, rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.0
            .try_send(Job {
                request,
                cancelled: cancelled.clone(),
                end,
                reply,
            })
            .map_err(|_| Error::WebRequest)?;
        loop {
            if let Err(err) = check(stop, end) {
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

impl Drive for WebApi {
    fn browse(&self, parent: &str, stop: &AtomicBool, end: Instant) -> Result<Vec<Entry>> {
        if !valid_id(parent) {
            return Err(Error::Protocol);
        }
        let rows = self.call(
            json!({"op":"list","fid":parent,"limit":MAX_ROWS}),
            stop,
            end,
        )?;
        let Value::Array(rows) = rows else {
            return Err(Error::Protocol);
        };
        let count = rows.len() as u64;
        entries_from_rows(rows.into_iter().map(Ok), parent, count)
    }

    fn download(&self, item: &Entry, dir: &Path, stop: &AtomicBool, end: Instant) -> Result<()> {
        if !valid_id(&item.id) || !normal_name(&item.name) || item.dir || item.size > MAX_COPY {
            return Err(Error::Protocol);
        }
        let data = self.call(
            json!({"op":"get","fid":item.id,"name":item.name,"size":item.size,
            "path":dir.join("payload").to_str().ok_or(Error::Local)?}),
            stop,
            end,
        )?;
        let [updated, hash]: [Value; 2] =
            serde_json::from_value(data).map_err(|_| Error::Protocol)?;
        if format!("{updated}:{hash}") != item.version {
            return Err(Error::Changed);
        }
        fs::rename(dir.join("payload"), dir.join(&item.name)).map_err(|_| Error::Local)
    }

    fn change(
        &self,
        parent: &str,
        op: Change<'_>,
        stop: &AtomicBool,
        end: Instant,
    ) -> Result<String> {
        if !valid_id(parent) {
            return Err(Error::Protocol);
        }
        let source_ok = |id: &str| valid_id(id) && id != "0" && id != parent;
        let request = match op {
            Change::Folder(name) if normal_name(name) => {
                json!({"op":"mkdir","fid":parent,"name":name})
            }
            Change::Rename(old, name) if source_ok(&old.id) && normal_name(name) => {
                json!({"op":"rename","fid":parent,"source":old.id,"name":name})
            }
            Change::Move(id) if source_ok(id) => json!({"op":"move","fid":parent,"source":id}),
            Change::Upload(path)
                if path.is_absolute()
                    && path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(normal_name) =>
            {
                let meta = fs::symlink_metadata(path).map_err(|_| Error::Local)?;
                if !meta.is_file() || meta.len() > MAX_COPY {
                    return Err(Error::Limit);
                }
                json!({"op":"upload","fid":parent,"path":path.to_str().ok_or(Error::Local)?})
            }
            _ => return Err(Error::Protocol),
        };
        self.call(request, stop, end)?
            .as_str()
            .filter(|s| source_ok(s))
            .map(str::to_owned)
            .ok_or(Error::Protocol)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn webapi_bridge_stages_only_selected_bytes_and_handles_expiry_change_and_timeout() {
        let root = private_dir().unwrap();
        let package = root.path().join("quarkpan");
        fs::create_dir(&package).unwrap();
        fs::write(
            package.join("__init__.py"),
            r#"
import time
class NotLoggedIn(Exception):
    pass
class QuarkClient:
    def list(self, parent):
        if parent == "expired":
            raise NotLoggedIn("private message")
        if parent == "timeout":
            time.sleep(10)
        yield dict(fid="folder", file_name="文档", dir=True, pdir_fid=parent)
        yield self.info("file")
    def info(self, fid):
        return dict(fid=fid, file_name="云.txt", file=True, size=3,
                    pdir_fid="0", updated_at=15, md5="version")
    def download(self, fid, dest):
        assert fid == "file"
        dest.write_bytes(b"abc")
"#,
        )
        .unwrap();
        let drive = WebApi::worker(root.path().into(), "python3".into(), IDLE).unwrap();
        let stop = AtomicBool::new(false);
        let end = Instant::now() + Duration::from_secs(8);
        let rows = drive.browse("0", &stop, end).unwrap();
        assert!(rows[0].dir && !rows[1].dir);
        assert_eq!(rows[0].name, "文档");
        let copy = stage(&drive, rows[1].clone(), &stop).unwrap();
        assert_eq!(fs::read(copy.source).unwrap(), b"abc");
        let mut changed = rows[1].clone();
        changed.version.clear();
        assert_eq!(stage(&drive, changed, &stop).unwrap_err(), Error::Changed);
        assert_eq!(
            drive.browse("expired", &stop, end).err(),
            Some(Error::WebLogin)
        );
        assert_eq!(
            drive.browse("mismatch", &stop, end).err(),
            Some(Error::Protocol)
        );
        assert_eq!(
            drive
                .browse(
                    "timeout",
                    &stop,
                    Instant::now() + Duration::from_millis(100)
                )
                .err(),
            Some(Error::Interrupted)
        );
        assert_eq!(
            drive.change("0", Change::Folder("../deny"), &stop, end),
            Err(Error::Protocol)
        );
    }

    #[test]
    fn quark_webapi_keeps_one_client_and_stops_idle_requests_on_drop() {
        let root = private_dir().unwrap();
        let package = root.path().join("quarkpan");
        fs::create_dir(&package).unwrap();
        fs::write(
            package.join("__init__.py"),
            r#"
from pathlib import Path
class NotLoggedIn(Exception):
    pass
class QuarkClient:
    def __init__(self):
        self.record("init")
    def record(self,line):
        with Path(__file__).with_name("calls").open("a") as f:
            print(line,file=f)
    def member(self):
        self.record("ping")
    def mkdir(self,name,parent):
        assert (name,parent)==("docs","0")
        return "folder"
    def upload(self,path,parent):
        assert path.read_bytes()==b"abc" and parent=="folder"
        return dict(fid="file")
    def move(self,ids,parent):
        assert ids==["file"] and parent=="0"
        self.record("moved")
    def rename(self,fid,name):
        assert (fid,name)==("file","new")
        self.record("renamed")
"#,
        )
        .unwrap();
        let idle = Duration::from_millis(60);
        let drive = WebApi::worker(root.path().into(), "python3".into(), idle).unwrap();
        let stop = AtomicBool::new(false);
        let end = Instant::now() + Duration::from_secs(5);
        let path = root.path().join("data");
        fs::write(&path, b"abc").unwrap();
        let folder = drive
            .change("0", Change::Folder("docs"), &stop, end)
            .unwrap();
        let id = drive
            .change(&folder, Change::Upload(&path), &stop, end)
            .unwrap();
        let second = drive.clone();
        drop(drive);
        second.change("0", Change::Move(&id), &stop, end).unwrap();
        let item = Entry {
            id,
            name: "data".into(),
            size: 3,
            dir: false,
            version: "1".into(),
        };
        second
            .change("0", Change::Rename(&item, "new"), &stop, end)
            .unwrap();
        let calls = || fs::read_to_string(package.join("calls")).unwrap();
        while !calls().contains("ping") {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(second);
        std::thread::sleep(idle);
        let before = calls();
        assert_eq!(before.matches("init").count(), 1);
        assert!(before.contains("moved") && before.contains("renamed"));
        std::thread::sleep(idle * 3);
        assert_eq!(before, calls());
    }
}

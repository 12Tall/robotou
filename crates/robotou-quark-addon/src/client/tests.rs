use super::*;
use std::{fs, os::unix::fs::PermissionsExt, sync::atomic::AtomicUsize};

// Exercise the packaged modules and the real worker protocol without a network
// or an existing user profile. Replace only the provider's HTTP and file I/O.
const FIXTURE: &str = r#"#!/usr/bin/python3 -I
import sys
from pathlib import Path
sys.path.insert(0, str(Path.cwd()))
from quarkpan import auth, QuarkClient, NotLoggedIn, QuarkError
import requests
class Response:
    status_code = 200
    def json(self):
        return {"code": 0, "data": {}}
def offline(self, method, url, **kw):
    if url == "https://test.example.invalid/blob":
        if method.upper() == "PUT":
            body = kw["data"]
            assert body.read(1) == b"o"
            if kw["params"]["uploadId"] == "stall":
                import time
                time.sleep(30)
            assert body.read() == b"k"
            response = Response()
            response.headers = {"ETag": "test"}
            return response
        assert method.upper() == "POST" and b"test" in kw["data"]
        return Response()
    assert method == "GET" and url.endswith("/member")
    # A successful idle check can refresh a cookie other than __puus.
    self.cookies.set("fixture_login", "renewed", domain="example.invalid", secure=True)
    return Response()
requests.Session.request = offline
class Clock:
    monotonic = auth.time.monotonic
    sleep = staticmethod(lambda _: None)
auth.time = Clock
sequence = iter([auth.WAITING, auth.EXPIRED, auth.OK])
def get(self, url, params):
    if url == auth.TOKEN_URL:
        return dict(status=auth.OK, data=dict(members=dict(token="fixture")))
    if url == auth.TICKET_URL:
        return dict(status=next(sequence), data=dict(members=dict(service_ticket="fixture")))
    assert url == auth.ACCOUNT_URL
    self.session.cookies.set("fixture_login", "initial", domain="example.invalid", secure=True)
    return dict(success=True)
auth.QRLogin._get = get
provider_request = QuarkClient.request
def config(self, method, path, *args, **kwargs):
    if path == "/file/upload/pre":
        return dict(data=dict(task_id="task", bucket="test", upload_url="example.invalid",
                              obj_key="blob", upload_id=kwargs["body"]["pdir_fid"]),
                    metadata=dict(part_size=32))
    if path == "/file/update/hash":
        return {}
    if path == "/file/upload/auth":
        return {"auth_key": "fixture"}
    if path == "/file/upload/finish":
        return {"fid": "2"}
    if path == "/file":
        if kwargs["body"]["file_name"] == "duplicate":
            raise QuarkError(23008, "test duplicate")
        return {"fid": "created"}
    if path != "/config":
        return provider_request(self, method, path, *args, **kwargs)
    assert method == "GET"
    # Account validation can trigger a save before login calls save again.
    self.save()
    return {}
QuarkClient.request = config
row = dict(fid="1", file_name="note", size=2, updated_at=123)
def listing(self, fid):
    expected = "renewed" if (self.cookie_file.parent / "ping").exists() else "initial"
    if self.session.cookies.get("fixture_login", domain="example.invalid") != expected:
        raise NotLoggedIn(31001, "invalid test session")
    return [row]
QuarkClient.list = listing
QuarkClient.info = lambda self,fid: row
QuarkClient.download = lambda self,fid,path: path.write_bytes(b"ok")
member = QuarkClient.member
def keepalive(self):
    member(self)
    (self.cookie_file.parent / "ping").touch()
QuarkClient.member = keepalive
sys.argv = sys.argv[5:]
exec(compile(sys.argv[0], "worker.py", "exec"))
"#;

fn fixture(dir: &Path) -> Client {
    let python = dir.join("fixture");
    fs::write(&python, FIXTURE).unwrap();
    fs::set_permissions(&python, fs::Permissions::from_mode(0o700)).unwrap();
    Client::worker(dir.into(), python, Duration::from_millis(100)).unwrap()
}

fn call(client: &Client, request: Value) -> Result<Value> {
    client.call(
        request,
        &AtomicBool::default(),
        Instant::now() + Duration::from_secs(5),
    )
}

#[test]
fn scan_refresh_confirm_read_write_keepalive_and_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let client = fixture(root);
    let list = json!({"op":"list","fid":"0","limit":5});
    assert_eq!(call(&client, list.clone()), Err(Error::WebLogin));
    assert!(!client.session_available());
    let pages = Arc::new(AtomicUsize::new(0));
    let shown = pages.clone();
    let profile = root.join("session.json");
    let pending = profile.clone();
    client
        .login(
            &AtomicBool::default(),
            move |_| {
                shown.fetch_add(1, Ordering::SeqCst);
                true
            },
            move || !pending.exists(),
        )
        .unwrap();
    assert_eq!(pages.load(Ordering::SeqCst), 2);
    assert!(client.session_available());
    assert_eq!(
        fs::metadata(profile).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(call(&client, list.clone()).unwrap()[0]["filename"], "note");
    assert_eq!(
        call(&client, json!({"op":"mkdir","fid":"0","name":"test"})).unwrap(),
        "created"
    );
    assert_eq!(
        call(&client, json!({"op":"mkdir","fid":"0","name":"duplicate"})),
        Err(Error::Exists)
    );
    let copy = root.join("copy");
    call(
        &client,
        json!({"op":"get","path":copy,"fid":"1","size":2,"name":"note"}),
    )
    .unwrap();
    assert_eq!(
        call(&client, json!({"op":"upload","path":copy,"fid":"0"})).unwrap(),
        "2"
    );
    let ping = root.join("ping");
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ping.exists() && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    assert!(ping.is_file());
    client.stop();
    let reopened = fixture(root);
    assert!(reopened.session_available());
    assert_eq!(call(&reopened, list).unwrap()[0]["fid"], "1");
}

#[test]
fn cancelled_rescan_preserves_the_previous_sign_in() {
    let temp = tempfile::tempdir().unwrap();
    let first = fixture(temp.path());
    first
        .login(&AtomicBool::default(), |_| true, || true)
        .unwrap();
    first.stop();
    let second = fixture(temp.path());
    assert_eq!(
        second.login(&AtomicBool::default(), |_| true, || false),
        Err(Error::Interrupted)
    );
    second.stop();
    let reopened = fixture(temp.path());
    let list = json!({"op":"list","fid":"0","limit":1});
    assert_eq!(call(&reopened, list).unwrap()[0]["fid"], "1");
}

#[test]
fn dismissed_or_superseded_scan_does_not_persist() {
    let temp = tempfile::tempdir().unwrap();
    let client = fixture(temp.path());
    for display in [false, true] {
        assert_eq!(
            client.login(&AtomicBool::default(), move |_| display, || false),
            Err(Error::Interrupted)
        );
        assert!(!temp.path().join("session.json").exists());
    }
    assert_eq!(call(&client, json!({"op":"login"})), Err(Error::Protocol));
    assert_eq!(
        call(&client, json!({"op":"list","fid":"0","limit":1})),
        Err(Error::WebLogin)
    );
}

#[test]
fn only_accept_provider_scan_pages() {
    assert!(scan_url("https://su.quark.cn/4_eMHBJ?token=example"));
    for url in [
        "http://su.quark.cn/4_eMHBJ?token=example",
        "https://su.quark.cn/4_eMHBJ?token=",
        "https://su.quark.cn/other?token=example",
        "https://su.quark.cn.example.org/4_eMHBJ?token=example",
    ] {
        assert!(!scan_url(url));
    }
}

#[test]
fn disable_during_scan_interrupts_waiters_and_blocks_new_calls() {
    let temp = tempfile::tempdir().unwrap();
    let client = fixture(temp.path());
    let other = client.clone();
    let (shown, received) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let login = std::thread::spawn(move || {
        other.login(
            &AtomicBool::default(),
            move |_| {
                let _ = shown.send(());
                wait.recv_timeout(Duration::from_secs(5)).is_ok()
            },
            || true,
        )
    });
    received.recv_timeout(Duration::from_secs(5)).unwrap();
    let list = json!({"op":"list","fid":"0","limit":1});
    assert_eq!(call(&client, list.clone()), Err(Error::WebLogin));
    client.stop();
    release.send(()).unwrap();
    assert_eq!(login.join().unwrap(), Err(Error::Interrupted));
    assert_eq!(call(&client, list), Err(Error::Interrupted));
    assert!(!temp.path().join("session.json").exists());
}

#[test]
fn upload_progress_cancellation_and_timeout_release_the_worker_for_browsing() {
    let temp = tempfile::tempdir().unwrap();
    let client = fixture(temp.path());
    client
        .login(&AtomicBool::default(), |_| true, || true)
        .unwrap();
    let copy = temp.path().join("binary");
    fs::write(&copy, b"ok").unwrap();
    let (send, progress) = mpsc::channel();
    let uploader = client.clone().with_upload_progress(move |done, total| {
        send.send((done, total)).unwrap();
    });
    for cancel in [true, false] {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let worker = uploader.clone();
        let request = json!({"op":"upload","path":copy,"fid":"stall"});
        let thread = std::thread::spawn(move || {
            worker.call(request, &flag, Instant::now() + Duration::from_secs(1))
        });
        assert_eq!(
            progress.recv_timeout(Duration::from_secs(2)).unwrap(),
            (1, 2)
        );
        if cancel {
            stop.store(true, Ordering::Release);
        }
        assert_eq!(thread.join().unwrap(), Err(Error::Interrupted));
        assert_eq!(
            call(&client, json!({"op":"list","fid":"0","limit":1})).unwrap()[0]["fid"],
            "1"
        );
    }
    assert_eq!(
        call(&uploader, json!({"op":"upload","path":copy,"fid":"0"})).unwrap(),
        "2"
    );
    assert_eq!(progress.try_iter().collect::<Vec<_>>(), [(1, 2), (2, 2)]);
}

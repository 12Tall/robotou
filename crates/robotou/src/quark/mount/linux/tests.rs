use super::super::{exchange, Drive, Entry, Error, Result as DriveResult, Source};
use super::*;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use std::time::Instant;

#[derive(Default)]
struct Fake(AtomicUsize);
fn entry(name: &str, id: &str, dir: bool) -> Entry {
    Entry {
        version: String::new(),
        name: name.into(),
        id: id.into(),
        dir,
        size: if dir { 0 } else { 6 },
    }
}
fn root() -> Entry {
    entry("相册", "private_cloud_folder", true)
}
impl Drive for Fake {
    fn browse(&self, id: &str, _: &AtomicBool, _: Instant) -> DriveResult<Vec<Entry>> {
        assert_eq!(id, "private_cloud_folder");
        Ok(vec![entry("样例.bin", "private_cloud_id", false)])
    }
    fn download(&self, item: &Entry, path: &Path, _: &AtomicBool, _: Instant) -> DriveResult<()> {
        assert_eq!(item.id, "private_cloud_id");
        self.0.fetch_add(1, Ordering::SeqCst);
        fs::write(path.join(&item.name), b"abc\0ef").unwrap();
        Ok(())
    }
}

#[test]
fn quark_full_duplex_reads_only_requested_ranges_and_reuses_one_client_copy() {
    let drive = Arc::new(Fake::default());
    let provider = drive.clone();
    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (ready, ack) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        exchange(
            vec![(client.try_clone().unwrap(), client)],
            &*provider,
            root(),
            &Arc::default(),
            false,
            |_| ready.send(()).unwrap(),
        )
    });
    server.write_all(HELLO).unwrap();
    let mut reader = BufReader::new(server.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(!line.contains("private_cloud"));
    let nodes = manifest(line.as_bytes()).unwrap();
    assert_eq!(drive.0.load(Ordering::SeqCst), 0);
    let (tx, rx) = mpsc::sync_channel(1);
    let view = View {
        generation: None,
        writable: false,
        nodes,
        rx,
        since: SystemTime::now(),
        times: Default::default(),
    };
    assert_eq!(view.children(1).collect::<Vec<_>>(), [(2, "样例.bin")]);
    assert_eq!(view.attr(1).unwrap().perm, 0o500);
    assert_eq!(view.attr(2).unwrap().perm, 0o400);
    assert!(OPTIONS.contains(&MountOption::RO) && OPTIONS.contains(&MountOption::NoExec));
    server.write_all(READY).unwrap();
    ack.recv_timeout(Duration::from_secs(3)).unwrap();
    let input = std::thread::spawn(move || {
        for _ in 0..2 {
            tx.send(frame(&mut reader).unwrap()).unwrap();
        }
    });
    assert_eq!(view.range(&mut server, 2, 2, 2).unwrap(), b"c\0");
    assert_eq!(view.range(&mut server, 2, 0, 100).unwrap(), b"abc\0ef");
    assert!(view.range(&mut server, 2, 6, 1).unwrap().is_empty());
    assert_eq!(view.range(&mut server, 99, 0, 1), Err(libc::ENOENT));
    assert_eq!(view.range(&mut server, 1, 0, 1), Err(libc::EISDIR));
    assert_eq!(view.range(&mut server, 2, -1, 1), Err(libc::EINVAL));
    input.join().unwrap();
    assert_eq!(drive.0.load(Ordering::SeqCst), 1);
    server.shutdown(std::net::Shutdown::Both).unwrap();
    assert_eq!(worker.join().unwrap(), Err(Error::Mount));
}

#[test]
fn quark_mount_rejects_out_of_scope_requests_before_download() {
    let drive = Fake::default();
    let stop = AtomicBool::new(false);
    let (mut source, _) = Source::inventory(&drive, root(), &stop).unwrap();
    for (ino, offset, size) in [
        (0u32, 0u64, 2u32),
        (1, 0, 1),
        (3, 0, 2),
        (2, 7, 3),
        (2, 0, CHUNK + 1),
    ] {
        let mut bytes = [0; 16];
        bytes[..4].copy_from_slice(&ino.to_be_bytes());
        bytes[4..12].copy_from_slice(&offset.to_be_bytes());
        bytes[12..].copy_from_slice(&size.to_be_bytes());
        assert_eq!(source.read(&drive, &stop, bytes), Err(Error::Protocol));
    }
    assert_eq!(drive.0.load(Ordering::SeqCst), 0);
}

#[test]
fn quark_mount_point_refuses_data_links_and_busy_directories() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("point");
    let guard = prepare(home.path(), &path).unwrap();
    assert!(prepare(home.path(), &path).is_err());
    drop(guard);
    let link = home.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(prepare(home.path(), &link).is_err());
    fs::write(path.join("keep"), "ok").unwrap();
    assert!(prepare(home.path(), &path).is_err());
    assert_eq!(fs::read(path.join("keep")).unwrap(), b"ok");
}

#[test]
fn quark_manifest_and_response_lengths_are_bounded_and_eof_releases_reads() {
    let row = r#"[{"parent":1,"dir":true,"name":"root","size":0},{"parent":1,"dir":false,"name":"ok","size":1}]"#;
    assert!(manifest(row.as_bytes()).is_err());
    let valid = format!("{row}\n");
    for invalid_line in [
        valid.replace("ok", ".."),
        valid.replace("1,\"dir\":false", "2,\"dir\":false"),
        valid.replace("ok", "a/b"),
    ] {
        assert!(manifest(invalid_line.as_bytes()).is_err());
    }
    assert!(frame(&mut &(CHUNK + 1).to_be_bytes()[..]).is_err());
    assert!(frame(&mut &[0, 0, 0, 3, 1][..]).is_err());
    let (tx, rx) = mpsc::channel();
    drop(tx);
    let view = View {
        generation: None,
        writable: false,
        nodes: manifest(valid.as_bytes()).unwrap(),
        rx,
        since: SystemTime::now(),
        times: Default::default(),
    };
    assert_eq!(view.range(&mut Vec::new(), 2, 0, 1), Err(libc::EIO));
}

#[test]
#[ignore = "requires the built robotou, a loopback sshd and /dev/fuse"]
fn quark_real_ssh_mount_lazily_reads_then_detaches_when_cancelled() {
    use std::process::Stdio;
    crate::remote_tests::with_quark_ssh_fixture(|ssh, home| {
        let mut child = super::super::ssh_command(&ssh, "outage-host", super::super::Mode::Read)
            .unwrap()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let point = home.join("Robotou-Quark");
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let provider = Arc::new(Fake::default());
        let drive = provider.clone();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = super::super::serve(
                std::slice::from_mut(&mut child),
                &*drive,
                root(),
                &cancel,
                false,
                |_| tx.send(()).unwrap(),
            );
            let status = child.wait().unwrap();
            (result, status)
        });
        rx.recv_timeout(Duration::from_secs(12)).unwrap();
        assert_eq!(provider.0.load(Ordering::SeqCst), 0);
        let path = point.join("样例.bin");
        assert_eq!(fs::read(&path).unwrap(), b"abc\0ef");
        assert!(fs::write(&path, "deny").is_err());
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
        stop.store(true, Ordering::Release);
        let (result, status) = worker.join().unwrap();
        assert_eq!(result, Err(Error::Interrupted));
        assert!(status.success());
        assert!(fs::read_dir(&point).unwrap().next().is_none());
    });
}

fn exercise_writable_mount(mut cmd: std::process::Command, home: &Path) {
    use super::super::store::tests as cloud;
    use std::io::{Seek, SeekFrom};
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let point = home.join("Robotou-Quark");
    let stop = Arc::new(AtomicBool::new(false));
    let cancel = stop.clone();
    let provider = Arc::new(cloud::Memory::with_root());
    let drive = provider.clone();
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = super::super::serve(
            std::slice::from_mut(&mut child),
            &*drive,
            cloud::root(),
            &cancel,
            true,
            |_| tx.send(()).unwrap(),
        );
        let status = child.wait().unwrap();
        (result, status)
    });
    rx.recv_timeout(Duration::from_secs(12)).unwrap();
    let existing = point.join("data");
    let mut file = File::options().write(true).open(&existing).unwrap();
    file.seek(SeekFrom::Start(1)).unwrap();
    file.write_all(b"X").unwrap();
    assert_eq!(fs::read(&existing).unwrap(), b"aXc");
    assert_eq!(provider.bytes("data").unwrap(), b"abc");
    file.sync_all().unwrap();
    drop(file);
    assert_eq!(provider.bytes("data").unwrap(), b"aXc");
    assert!(provider.archived(b"abc"));
    fs::write(&existing, b"version2").unwrap();
    assert_eq!(fs::read(&existing).unwrap(), b"version2");
    assert_eq!(provider.bytes("data").unwrap(), b"version2");
    assert!(provider.archived(b"aXc"));
    // Exercise both actual robotou save paths, including the server's sibling temp file.
    robotou_core::workspace_fs::write_local(&existing, b"workspace save", true).unwrap();
    assert_eq!(provider.bytes("data").unwrap(), b"workspace save");
    assert!(provider.archived(b"version2"));
    {
        use robotou_server::{files::Upload, proto::WriteBase};
        let mut upload = Upload::start(existing.to_str().unwrap(), WriteBase::Any).unwrap();
        upload.write(b"server save").unwrap();
        upload.commit().unwrap();
    }
    assert_eq!(fs::read(&existing).unwrap(), b"server save");
    assert!(provider.archived(b"workspace save"));
    assert_eq!(fs::read_dir(&point).unwrap().count(), 1);
    let upper = point.join("DATA");
    fs::rename(&existing, &upper).unwrap();
    assert!(!existing.exists());
    assert_eq!(fs::read(&upper).unwrap(), b"server save");
    assert_eq!(provider.bytes("DATA").unwrap(), b"server save");
    let existing = upper;
    let named = point.join("改名后.txt");
    fs::rename(&existing, &named).unwrap();
    assert!(!existing.exists());
    assert_eq!(fs::read(&named).unwrap(), b"server save");
    fs::write(&named, b"after rename").unwrap();
    assert_eq!(provider.bytes("改名后.txt").unwrap(), b"after rename");
    fs::remove_file(&named).unwrap();
    assert!(provider.archived(b"after rename"));
    assert!(!existing.exists());
    let folder = point.join("new");
    fs::create_dir(&folder).unwrap();
    let file = folder.join("测试.txt");
    fs::write(&file, b"new file").unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"new file");
    let upper = point.join("NEW");
    fs::rename(&folder, &upper).unwrap();
    assert!(!folder.exists());
    assert_eq!(fs::read(upper.join("测试.txt")).unwrap(), b"new file");
    let folder = upper;
    let renamed = point.join("改名后的目录");
    fs::create_dir(&renamed).unwrap();
    assert_eq!(
        fs::rename(&renamed, &folder).unwrap_err().raw_os_error(),
        Some(libc::ENOTEMPTY)
    );
    assert!(fs::rename(folder.join("测试.txt"), &renamed).is_err());
    assert!(fs::rename(&renamed, folder.join("测试.txt")).is_err());
    fs::rename(&folder, &renamed).unwrap();
    assert!(!folder.exists());
    let folder = renamed;
    let file = folder.join("测试.txt");
    assert_eq!(fs::read(&file).unwrap(), b"new file");
    assert!(fs::rename(&file, folder.join("Robotou-Recovery")).is_err());
    assert!(fs::remove_dir(&folder).is_err());
    let target = point.join("收件箱");
    fs::create_dir(&target).unwrap();
    let incoming = target.join("测试.txt");
    fs::write(&incoming, b"old target").unwrap();
    fs::rename(&file, &incoming).unwrap();
    assert!(!file.exists());
    assert!(provider.archived(b"old target"));
    assert_eq!(fs::read(&incoming).unwrap(), b"new file");
    let moved = folder.join("改名并移动.txt");
    fs::rename(&incoming, &moved).unwrap();
    assert!(!incoming.exists());
    assert_eq!(fs::read(&moved).unwrap(), b"new file");
    let nested = target.join("嵌套");
    fs::create_dir(&nested).unwrap();
    fs::rename(&folder, &nested).unwrap();
    assert!(!folder.exists());
    let moved = nested.join("改名并移动.txt");
    fs::write(&moved, b"after move").unwrap();
    assert_eq!(fs::read(&moved).unwrap(), b"after move");
    assert!(provider.archived(b"new file"));
    assert!(fs::rename(&target, nested.join("cycle")).is_err());
    fs::remove_file(&moved).unwrap();
    assert!(provider.archived(b"after move"));
    fs::remove_dir(&nested).unwrap();
    fs::remove_dir(&target).unwrap();
    let kept = point.join("kept");
    fs::create_dir(&kept).unwrap();
    fs::write(kept.join("note.md"), b"kept contents").unwrap();
    fs::remove_file(kept.join("note.md")).unwrap();
    fs::rename(&kept, point.join("renamed")).unwrap();
    stop.store(true, Ordering::Release);
    let (result, status) = worker.join().unwrap();
    assert_eq!(result, Err(Error::Interrupted));
    assert!(status.success());
    assert!(fs::read_dir(point).unwrap().next().is_none());

    // Restore the file deleted via FUSE after the local or SSH helper has detached.
    use super::super::recovery;
    let stop = AtomicBool::new(false);
    let path = vec![(cloud::root().id, cloud::root().name)];
    let page = recovery::history(&*provider, &stop, &path, "").unwrap();
    let note = page
        .items
        .iter()
        .find(|b| b.item.name == "note.md")
        .unwrap();
    let original = recovery::original(&*provider, &stop, &path, note.clone())
        .unwrap()
        .unwrap();
    assert_eq!(original.folder.last().unwrap().1, "renamed");
    let restored =
        recovery::restore(&*provider, &stop, &original.folder, &original.backup).unwrap();
    let check = tempfile::tempdir().unwrap();
    provider
        .download(&restored, check.path(), &stop, Instant::now())
        .unwrap();
    assert_eq!(
        fs::read(check.path().join("note.md")).unwrap(),
        b"kept contents"
    );
    let backup = page
        .items
        .iter()
        .find(|b| b.item.name == "改名并移动.txt")
        .unwrap();
    // Its parents were removed after deletion. Never recreate them automatically.
    assert!(recovery::original(&*provider, &stop, &path, backup.clone())
        .unwrap()
        .is_none());
    recovery::restore(&*provider, &stop, &path, backup).unwrap();
    assert_eq!(provider.bytes("改名并移动.txt").unwrap(), b"after move");
    assert!(provider.archived(b"new file"));
}

#[test]
#[ignore = "requires the built robotou and Linux /dev/fuse"]
fn quark_real_writable_local_mount() {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = std::process::Command::new(std::env::var_os("ROBOTOU_TEST_EXE").unwrap());
    cmd.arg("__quark_mount_rw_v2")
        .env("HOME", home.path())
        .current_dir(home.path());
    exercise_writable_mount(cmd, home.path());
}

#[test]
#[ignore = "requires a loopback sshd, the built robotou and Linux /dev/fuse"]
fn quark_real_writable_ssh_mount() {
    crate::remote_tests::with_quark_ssh_fixture(|ssh, home| {
        exercise_writable_mount(
            super::super::ssh_command(&ssh, "outage-host", super::super::Mode::Write).unwrap(),
            home,
        );
    });
}

#[test]
fn shared_mount_waits_for_both_peers_routes_ranges_and_ends_on_either_eof() {
    let drive = Arc::new(Fake::default());
    let timeout = Duration::from_secs(4);
    let (local, mut a) = UnixStream::pair().unwrap();
    let (remote, mut b) = UnixStream::pair().unwrap();
    let (ready, ack) = mpsc::channel();
    let provider = drive.clone();
    let worker = std::thread::spawn(move || {
        let pipes = [local, remote]
            .into_iter()
            .map(|s| (s.try_clone().unwrap(), s))
            .collect();
        exchange(pipes, &*provider, root(), &Arc::default(), false, |_| {
            ready.send(()).unwrap()
        })
    });
    for stream in [&mut a, &mut b] {
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
        stream.write_all(HELLO).unwrap();
    }
    let read_manifest = |stream: &UnixStream| {
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        assert!(!line.contains("private_cloud"));
        assert_eq!(manifest(line.as_bytes()).unwrap().len(), 2);
        line
    };
    assert_eq!(read_manifest(&a), read_manifest(&b));
    a.write_all(READY).unwrap();
    assert!(ack.recv_timeout(Duration::from_millis(100)).is_err());
    b.write_all(READY).unwrap();
    ack.recv_timeout(timeout).unwrap();
    assert_eq!(drive.0.load(Ordering::SeqCst), 0);
    let range = |s: &mut UnixStream, offset: u64| {
        s.write_all(&2u32.to_be_bytes()).unwrap();
        s.write_all(&offset.to_be_bytes()).unwrap();
        s.write_all(&2u32.to_be_bytes()).unwrap();
        frame(s).unwrap().unwrap()
    };
    std::thread::scope(|scope| {
        let local = scope.spawn(|| range(&mut a, 0));
        let remote = scope.spawn(|| range(&mut b, 3));
        assert_eq!(local.join().unwrap(), b"ab");
        assert_eq!(remote.join().unwrap(), b"\0e");
    });
    assert_eq!(drive.0.load(Ordering::SeqCst), 1);
    b.shutdown(std::net::Shutdown::Both).unwrap();
    assert_eq!(worker.join().unwrap(), Err(Error::Interrupted));
    // The read half may stay alive until our socket closes, but no more
    // requests can be served after one endpoint goes away.
    a.shutdown(std::net::Shutdown::Both).unwrap();
}

#[test]
fn shared_mount_rejects_writers_and_partial_handshakes() {
    for writable in [true, false] {
        let pipes = (0..2)
            .map(|_| (std::io::Cursor::new(*b"RQW2OPEN"), Vec::<u8>::new()))
            .collect();
        assert_eq!(
            exchange(
                pipes,
                &Fake::default(),
                root(),
                &Arc::default(),
                writable,
                |_| panic!("a partial or writable pair must never be published")
            ),
            Err(Error::Mount)
        );
    }
}

#[test]
#[ignore = "requires ROBOTOU_TEST_EXE, loopback sshd and /dev/fuse"]
fn quark_real_shared_mount_reads_once_on_local_and_ssh_and_detaches_both() {
    use std::os::unix::fs::MetadataExt;
    crate::remote_tests::with_quark_ssh_fixture(|ssh, home| {
        let tmp = tempfile::tempdir().unwrap();
        let mut local = std::process::Command::new(std::env::var_os("ROBOTOU_TEST_EXE").unwrap());
        local.env("HOME", tmp.path()).arg("__quark_mount_v1");
        let remote =
            super::super::ssh_command(&ssh, "outage-host", super::super::Mode::Read).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let drive = Arc::new(Fake::default());
        let provider = drive.clone();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            super::super::run_helpers(
                vec![remote, local],
                &*provider,
                root(),
                &cancel,
                false,
                |_| tx.send(()).unwrap(),
            )
        });
        rx.recv_timeout(Duration::from_secs(15)).unwrap();
        let points = [tmp.path(), home].map(|dir| dir.join("Robotou-Quark"));
        std::thread::scope(|scope| {
            for point in &points {
                scope.spawn(move || {
                    let path = point.join("样例.bin");
                    assert_eq!(fs::read(&path).unwrap(), b"abc\0ef");
                    assert!(fs::write(path, b"deny").is_err());
                    assert!(fs::write(point.join("new"), b"deny").is_err());
                });
            }
        });
        assert_eq!(drive.0.load(Ordering::SeqCst), 1);
        stop.store(true, Ordering::Release);
        assert_eq!(worker.join().unwrap(), Err(Error::Interrupted));
        for point in points {
            assert_eq!(
                point.metadata().unwrap().dev(),
                point.parent().unwrap().metadata().unwrap().dev()
            );
            assert!(fs::read_dir(point).unwrap().next().is_none());
        }
    });
}

#[test]
#[ignore = "requires ROBOTOU_TEST_EXE, loopback sshd and /dev/fuse"]
fn quark_real_shared_writes_are_visible_on_both_hosts_and_exclude_other_writers() {
    use super::super::{store::tests::Memory, Mode};
    use std::io::Write;
    crate::remote_tests::with_quark_ssh_fixture(|ssh, home| {
        let tmp = tempfile::tempdir().unwrap();
        let mut local = std::process::Command::new(std::env::var_os("ROBOTOU_TEST_EXE").unwrap());
        local.env("HOME", tmp.path()).arg("__quark_shared_rw_v3");
        let remote = super::super::ssh_command(&ssh, "outage-host", Mode::SharedWrite).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let drive = Arc::new(Memory::with_root());
        let provider = drive.clone();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            super::super::run_helpers(
                vec![remote, local],
                &*provider,
                super::super::store::tests::root(),
                &cancel,
                true,
                |event| {
                    if matches!(event, super::super::Event::Ready) {
                        tx.send(()).unwrap();
                    }
                },
            )
        });
        rx.recv_timeout(Duration::from_secs(15)).unwrap();
        let a = tmp.path().join("Robotou-Quark");
        let b = home.join("Robotou-Quark");
        let mut first = File::create(a.join("data")).unwrap();
        assert!(File::create(b.join("data")).is_err());
        first.write_all(b"local draft").unwrap();
        first.sync_all().unwrap();
        drop(first);
        assert_eq!(fs::read(b.join("data")).unwrap(), b"local draft");
        fs::write(b.join("data"), b"from remote").unwrap();
        assert_eq!(fs::read(a.join("data")).unwrap(), b"from remote");
        assert_eq!(drive.bytes("data").unwrap(), b"from remote");
        assert!(drive.archived(b"local draft"));
        fs::create_dir(a.join("docs")).unwrap();
        for _ in 0..10 {
            fs::write(b.join("docs/new"), b"new text").unwrap();
            assert_eq!(fs::read(a.join("docs/new")).unwrap(), b"new text");
            fs::rename(a.join("docs/new"), a.join("docs/renamed")).unwrap();
            assert!(b.join("docs/renamed").is_file());
            fs::remove_file(b.join("docs/renamed")).unwrap();
            assert!(!a.join("docs/renamed").exists());
        }
        stop.store(true, Ordering::Release);
        assert_eq!(worker.join().unwrap(), Err(Error::Interrupted));
        for point in [a, b] {
            assert!(fs::read_dir(point).unwrap().next().is_none());
        }
    });
}

#[test]
fn workspace_mount_path_and_cleanup_preserve_user_data() {
    let decode = |path: &[u8]| {
        let mut frame = (path.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(path);
        read_workspace_root(&frame[..])
    };
    for invalid in [
        b"".as_slice(),
        b"project",
        b"/x/../y",
        b"/a/.drive/b",
        b"/a\0b",
        &[b'/'; 4097],
    ] {
        assert!(decode(invalid).is_err());
    }
    let home = tempfile::tempdir().unwrap();
    let point = home.path().join(".drive");
    let guard = prepare(home.path(), &point).unwrap();
    assert!(point.is_dir());
    drop(guard);
    assert!(!point.exists());
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir(&point).unwrap();
    fs::set_permissions(&point, fs::Permissions::from_mode(0o770)).unwrap();
    assert!(prepare(home.path(), &point).is_err());
    fs::set_permissions(&point, fs::Permissions::from_mode(0o700)).unwrap();
    drop(prepare(home.path(), &point).unwrap());
    assert!(point.is_dir());
    fs::write(point.join("keep"), b"mine").unwrap();
    assert!(prepare(home.path(), &point).is_err());
    assert_eq!(fs::read(point.join("keep")).unwrap(), b"mine");
}

fn exercise_workspace_plugin(root: &Path) {
    use crate::plugin_tests::{ask, fake_plugins, wait_status};
    use serde_json::json;
    let home = tempfile::tempdir().unwrap();
    let (_run, link) = crate::agent_remote::server_for_tests();
    let mut app = crate::app::App::new_with_root(root);
    app.local_link = Some(link);
    app.load_plugins(fake_plugins(home.path(), "works", ""));
    let manifest = home.path().join("config/plugins/works/plugin.toml");
    let text = fs::read_to_string(&manifest)
        .unwrap()
        .replace("[\"read-files\"]", "[\"read-files\", \"write-files\"]");
    fs::write(&manifest, text).unwrap();
    app.execute("plugins.reload", vec!["works".into()]).unwrap();
    app.execute("plugins.enable", vec!["works".into()]).unwrap();
    app.answer_confirm(true);
    ask(
        &mut app,
        "works",
        "files/read",
        json!({"path": ".drive/notes/readme"}),
    );
    wait_status(&mut app, &json!({"text": "shared"}).to_string());
    ask(
        &mut app,
        "works",
        "files/write",
        json!({"path": ".drive/notes/plugin.txt", "text": "from plugin"}),
    );
    wait_status(&mut app, "ok 102 {}");
}

#[test]
#[ignore = "requires Linux FUSE and a local SSH test server"]
fn quark_real_workspace_drive_local_then_ssh_reuses_cloud_folder() {
    exercise_workspace_mount(false);
}

#[test]
#[ignore = "requires Linux FUSE and a local SSH test server"]
fn quark_real_workspace_drive_legacy_ssh_mounts_and_detaches() {
    exercise_workspace_mount(true);
}

fn exercise_workspace_mount(legacy: bool) {
    use super::super::store::tests::Memory;
    use super::super::{run_helpers, Event, Helpers, Root};
    use crate::quark::workspace::check_mount;
    let project = "工作区 $demo 'one'";
    let cloud = Arc::new(Memory::default());
    let tmp = tempfile::tempdir().unwrap();
    let exercise = |helpers: Helpers, base: &Path, first: bool| {
        let workspace = base.join(project);
        fs::create_dir(&workspace).unwrap();
        let point = workspace.join(".drive");
        let client = match &helpers {
            Helpers::Commands(_) => None,
            Helpers::Workspace(client) => Some(client.clone()),
        };
        assert_eq!(
            check_mount(client.as_ref(), &workspace),
            Err(Error::MountInvisible)
        );
        fs::create_dir(&point).unwrap();
        assert_eq!(
            check_mount(client.as_ref(), &workspace),
            Err(Error::MountInvisible)
        );
        fs::remove_dir(&point).unwrap();
        let drive = cloud.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let (tx, rx) = mpsc::channel();
        let task = std::thread::spawn(move || {
            run_helpers(
                helpers,
                &*drive,
                Root::Workspace(workspace),
                &cancel,
                true,
                |e| {
                    if matches!(e, Event::Ready) {
                        tx.send(()).unwrap();
                    }
                },
            )
        });
        rx.recv_timeout(Duration::from_secs(20)).unwrap();
        let root = point.parent().unwrap();
        check_mount(client.as_ref(), root).expect("Files must be able to open the reported mount");
        if let Some(client) = &client {
            let run = client
                .run(
                    &["/bin/ls".into(), "-la".into(), ".drive/".into()],
                    root.to_str().unwrap(),
                    &Default::default(),
                    &[],
                    Duration::from_secs(5),
                )
                .unwrap();
            assert_eq!(
                run.code,
                Some(0),
                "ls -la .drive/ failed on the workspace server"
            );
            assert!(String::from_utf8_lossy(&run.stdout).contains("notes"));
        }
        let old_helper = legacy && !first && robotou_quark_addon::WORKSPACE_HELPER.is_empty();
        assert_eq!(point.is_symlink(), old_helper);
        if !old_helper {
            let name = if first { "test" } else { "ssh-test" };
            for args in [
                vec!["mkdir", name],
                vec!["touch", "empty.txt"],
                vec!["touch", "-m", "-d", "@1700000000", "empty.txt"],
                vec!["touch", name],
            ] {
                let out = std::process::Command::new(args[0])
                    .args(&args[1..])
                    .current_dir(&point)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            let file = fs::metadata(point.join("empty.txt")).unwrap();
            assert_eq!(file.len(), 0);
            assert_eq!(file.mtime(), 1700000000);
            assert!(point.join(name).is_dir());
            let root = super::super::store::workspace_folder(&*cloud, &stop, project).unwrap();
            let items = cloud.browse(&root.id, &stop, Instant::now()).unwrap();
            assert!(items.iter().any(|e| e.dir && e.name == name));
            assert!(items
                .iter()
                .any(|e| !e.dir && e.name == "empty.txt" && e.size == 0));
        }
        let folder = point.join("notes");
        if first {
            fs::create_dir(point.join("inbox")).unwrap();
            fs::rename(point.join("inbox"), &folder).unwrap();
            fs::write(folder.join("readme"), b"initial").unwrap();
            robotou_core::workspace_fs::write_local(&folder.join("readme"), b"shared", true)
                .unwrap();
            exercise_workspace_plugin(point.parent().unwrap());
        } else {
            assert_eq!(fs::read(folder.join("readme")).unwrap(), b"shared");
            fs::create_dir(point.join("empty")).unwrap();
            fs::remove_dir(point.join("empty")).unwrap();
            if legacy {
                exercise_workspace_plugin(point.parent().unwrap());
            }
        }
        assert_eq!(
            robotou_core::workspace_fs::read_local(&folder.join("plugin.txt"), 128).unwrap(),
            b"from plugin"
        );
        stop.store(true, Ordering::Release);
        let _ = task.join().unwrap();
        assert_eq!(
            check_mount(client.as_ref(), root),
            Err(Error::MountInvisible)
        );
        assert!(
            fs::symlink_metadata(&point).is_err(),
            "created mount point left behind"
        );
        assert_eq!(fs::read_dir(point.parent().unwrap()).unwrap().count(), 0);
    };
    let mut local = std::process::Command::new(std::env::var_os("ROBOTOU_TEST_EXE").unwrap());
    local.env("HOME", tmp.path()).arg("__quark_workspace_v1");
    exercise(vec![local].into(), tmp.path(), true);
    crate::remote_tests::with_quark_ssh_fixture(|ssh, home| {
        if legacy {
            // Modify only this test server's private copy. In CI the current
            // binary still implements the unchanged RQW2 folder protocol.
            let installed = home.join(".robotou/bin/robotou");
            if let Some(old) = std::env::var_os("ROBOTOU_TEST_QUARK_LEGACY") {
                fs::copy(old, &installed).unwrap();
            } else {
                use std::os::unix::fs::PermissionsExt;
                fs::rename(&installed, installed.with_extension("real")).unwrap();
                fs::write(
                    &installed,
                    r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'robotou 0.10.5-linux.10 (abcdef0)'; exit; fi
exec "$0.real" "$@"
"#,
                )
                .unwrap();
                fs::set_permissions(&installed, fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        let (link, _) = robotou_remote::connection::link_once(&ssh, "outage-host").unwrap();
        let (client, generation) = link.pin_connected().unwrap();
        drop(ssh);
        exercise(Helpers::Workspace(client.clone()), home, false);
        assert_eq!(link.generation(), generation);
        assert!(!client.is_closed());
        if legacy {
            let workspace = home.join(project);
            let point = workspace.join(".drive");
            std::os::unix::fs::symlink("absent", &point).unwrap();
            assert_eq!(
                run_helpers(
                    Helpers::Workspace(client),
                    &Fake::default(),
                    Root::Workspace(workspace),
                    &Arc::default(),
                    true,
                    |_| panic!("unexpected mount")
                ),
                Err(if robotou_quark_addon::WORKSPACE_HELPER.is_empty() {
                    Error::MountLegacyPath
                } else {
                    Error::MountPath
                })
            );
            assert_eq!(fs::read_link(point).unwrap(), Path::new("absent"));
        }
    });
}

#[test]
#[ignore = "requires Linux FUSE"]
fn quark_real_workspace_drive_never_covers_existing_folder() {
    use super::super::{run_helpers, Root};
    let tmp = tempfile::tempdir().unwrap();
    let point = tmp.path().join(".drive");
    fs::DirBuilder::new().mode(0o700).create(&point).unwrap();
    fs::write(point.join("keep"), b"original").unwrap();
    let mut cmd = std::process::Command::new(std::env::var_os("ROBOTOU_TEST_EXE").unwrap());
    cmd.env("HOME", tmp.path()).arg("__quark_workspace_v1");
    let cloud = super::super::store::tests::Memory::default();
    assert_eq!(
        run_helpers(
            vec![cmd],
            &cloud,
            Root::Workspace(tmp.path().to_owned()),
            &Arc::default(),
            true,
            |_| panic!("unexpected mount")
        ),
        Err(Error::MountData)
    );
    assert_eq!(fs::read(point.join("keep")).unwrap(), b"original");
    assert!(cloud
        .browse("0", &AtomicBool::default(), Instant::now())
        .unwrap()
        .is_empty());
}

#[test]
fn quark_workspace_handshake_rejects_unknown_banners_and_reports_the_stage() {
    use super::super::{startup_error, BAD_PATH, BAD_ROOT, DEVICE, NOT_EMPTY, OCCUPIED, SESSION};
    for (word, error) in [
        (DEVICE, Error::MountDevice),
        (BAD_ROOT, Error::MountRoot),
        (BAD_PATH, Error::MountPath),
        (OCCUPIED, Error::MountBusy),
        (NOT_EMPTY, Error::MountData),
        (SESSION, Error::MountSession),
    ] {
        assert_eq!(startup_error(Some(word), false), error);
    }
    assert_eq!(startup_error(Some(b"MOTD"), false), Error::MountHelper);
    assert_eq!(startup_error(None, true), Error::MountSession);
}

#[test]
#[ignore = "isolated client, real SSH workspace, terminal and FUSE"]
fn quark_real_app_ssh_workspace() {
    use crate::app::App;
    const CHILD: &str = "ROBOTOU_QUARK_REHEARSAL";
    if std::env::var_os(CHILD).is_none() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        fs::create_dir_all(root.join("data/quark")).unwrap();
        fs::write(root.join("data/quark/session.json"), b"{}").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["quark_real_app_ssh_workspace", "--ignored", "--nocapture"])
            .env(CHILD, "1")
            .env("HOME", root)
            .env(robotou_core::config::HOME_ENV, root)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    fn wait(app: &mut App, predicate: impl Fn(&App) -> bool) {
        let start = Instant::now();
        while !predicate(app) {
            app.tick();
            assert!(
                start.elapsed() < Duration::from_secs(25),
                "{}",
                app.quark_drive_title()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    super::super::TEST_CLOUD.store(true, Ordering::Release);
    crate::addons::configure("[addons.quark]\nenabled = true\n").unwrap();
    assert!(robotou_quark_addon::Client::local()
        .unwrap()
        .session_available());
    crate::remote_tests::with_quark_ssh_outage(|ssh, home, cut, mend| {
        if let Some(old) = std::env::var_os("ROBOTOU_TEST_QUARK_LEGACY") {
            fs::copy(old, home.join(".robotou/bin/robotou")).unwrap();
        }
        let root = home.join("project");
        let point = root.join(".drive");
        let local = tempfile::tempdir().unwrap();
        let mut app = App::new_with_root(local.path());
        app.remote.ssh = ssh.clone();
        app.remote.transport = Arc::new(ssh);
        app.remote.open_files = crate::remote::open_on_server;
        app.remote.linker = None;
        app.remote.cache_base = Some(local.path().join("cache"));
        app.remote.hosts = robotou_remote::hosts::profiles_from_toml(&format!(
            "[[remote.hosts]]\nid = 'outage'\ndestination = 'outage-host'\nroot = '{}'\n",
            root.display()
        ))
        .unwrap();
        let terminal = app.docks.terminal;
        app.panes.insert(
            terminal,
            Box::new(robotou_term::TerminalPane::new(local.path().into())),
        );
        app.execute("remote.open", vec!["outage".into()]).unwrap();
        wait(&mut app, |app| app.remote.workspace.is_some());
        // Only the explicit F8 confirmation may start this workspace mount.
        use ratatui::crossterm::event::KeyCode;
        let toggle = |app: &mut App| {
            app.mode = crate::modes::Mode::Quark(Box::default());
            for code in [KeyCode::F(8), KeyCode::Down, KeyCode::Enter, KeyCode::Esc] {
                app.handle_key(code.into());
            }
        };
        assert!(!point.exists() && !crate::addons::quark_workspace_enabled());
        toggle(&mut app);
        wait(&mut app, |app| {
            app.quark_drive_title()
                .contains(crate::quark::tr("Mounted"))
        });
        let title = app.quark_drive_title();
        assert!(
            title.contains("outage-host") && title.contains(point.to_str().unwrap()),
            "{title}"
        );
        assert!(!local.path().join(".drive").exists());
        fs::write(point.join("note.txt"), "drive-ok").unwrap();
        app.execute("remote.terminal", Vec::new()).unwrap();
        wait(&mut app, |app| {
            app.panes[&terminal]
                .recent_output_in("outage (remote)", 30)
                .is_some_and(|s| s.contains("project"))
        });
        app.execute(
            "term.run",
            vec![if robotou_quark_addon::WORKSPACE_HELPER.is_empty() {
                "ls -la .drive/ && cat .drive/note.txt"
            } else {
                "mkdir .drive/test && touch .drive/test/empty && touch .drive/note.txt && cat .drive/note.txt"
            }.into()],
        )
        .unwrap();
        wait(&mut app, |app| {
            app.panes[&terminal]
                .recent_output_in("outage (remote)", 50)
                .is_some_and(|s| s.contains("drive-ok"))
        });
        if !robotou_quark_addon::WORKSPACE_HELPER.is_empty() {
            assert_eq!(fs::metadata(point.join("test/empty")).unwrap().len(), 0);
            assert!(!point.is_symlink());
        }
        // F5 rechecks the same mount without replacing the session.
        app.quark_workspace.refresh_mount();
        assert!(!app
            .quark_drive_title()
            .contains(crate::quark::tr("Mounted")));
        wait(&mut app, |app| {
            app.quark_drive_title()
                .contains(crate::quark::tr("Mounted"))
        });
        assert_eq!(fs::read(point.join("note.txt")).unwrap(), b"drive-ok");
        toggle(&mut app);
        wait(&mut app, |_| fs::symlink_metadata(&point).is_err());
        // Explicit profile opt-in still supports automatic mount and reconnect.
        crate::addons::configure("[addons.quark]\nenabled = true\nauto_mount = true\n").unwrap();
        wait(&mut app, |app| {
            app.quark_drive_title()
                .contains(crate::quark::tr("Mounted"))
        });
        crate::addons::set_runtime_enabled("quark", false).unwrap();
        wait(&mut app, |_| fs::symlink_metadata(&point).is_err());
        crate::addons::set_runtime_enabled("quark", true).unwrap();
        wait(&mut app, |app| {
            app.quark_drive_title()
                .contains(crate::quark::tr("Mounted"))
        });
        let link = app.remote.workspace.as_ref().unwrap().host_link().unwrap();
        let generation = link.generation();
        cut();
        // Let pipe EOF clean up before the client attempts to reconnect.
        let start = Instant::now();
        while point.symlink_metadata().is_ok()
            || fs::read_dir(&root).unwrap().flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".robotou-quark-")
            })
        {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "mount survived lost SSH connection"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        mend();
        wait(&mut app, |app| {
            link.generation() != generation
                && app
                    .quark_drive_title()
                    .contains(crate::quark::tr("Mounted"))
        });
        assert!(point.is_dir());
        crate::addons::set_runtime_enabled("quark", false).unwrap();
        wait(&mut app, |_| fs::symlink_metadata(&point).is_err());
        app.tick();
        assert!(!app
            .quark_drive_title()
            .contains(crate::quark::tr("Mounted")));
    });
}

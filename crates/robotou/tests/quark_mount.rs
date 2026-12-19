//! Opt-in kernel integration test. All paths and data belong to a disposable home.
#![cfg(target_os = "linux")]
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
#[ignore = "requires Linux /dev/fuse and permission to mount"]
fn quark_real_mount_reads_ranges_denies_writes_and_detaches_on_eof() {
    let home = tempfile::tempdir().unwrap();
    let point = home.path().join("Robotou-Quark");
    let mut helper = Command::new(env!("CARGO_BIN_EXE_robotou"))
        .arg("__quark_mount_v1")
        .env("HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut request = helper.stdout.take().unwrap();
    let mut response = helper.stdin.take().unwrap();
    let mut msg = [0; 4];
    request.read_exact(&mut msg).unwrap();
    assert_eq!(&msg, b"RQD1");
    let tree = r#"[{"parent":1,"name":"share","dir":true,"size":0},{"parent":1,"name":"文档","dir":true,"size":0},{"parent":2,"name":"test.bin","dir":false,"size":6}]"#;
    writeln!(response, "{tree}").unwrap();
    request.read_exact(&mut msg).unwrap();
    assert_eq!(&msg, b"OPEN");
    let serve = std::thread::spawn(move || {
        let mut packet = [0; 16];
        let mut requests = 0;
        while request.read_exact(&mut packet).is_ok() {
            assert_eq!(u32::from_be_bytes(packet[..4].try_into().unwrap()), 3);
            let start = u64::from_be_bytes(packet[4..12].try_into().unwrap()) as usize;
            let length = u32::from_be_bytes(packet[12..].try_into().unwrap());
            response.write_all(&length.to_be_bytes()).unwrap();
            response
                .write_all(&b"abc\0ef"[start..start + length as usize])
                .unwrap();
            requests += 1;
            if requests == 2 {
                break;
            }
        }
        requests
    });
    let file = point.join("文档/test.bin");
    assert_ne!(
        home.path().metadata().unwrap().dev(),
        point.metadata().unwrap().dev()
    );
    assert_eq!(
        fs::read_dir(&point)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .file_name(),
        "文档"
    );
    assert_eq!(file.metadata().unwrap().len(), 6);
    assert!(fs::write(&file, b"reject overwrite").is_err());
    assert!(fs::write(point.join("new"), b"reject create").is_err());
    let mut f = File::open(&file).unwrap();
    let mut slice = [0; 2];
    f.seek(SeekFrom::Start(2)).unwrap();
    f.read_exact(&mut slice).unwrap();
    assert_eq!(&slice, b"c\0");
    f.rewind().unwrap();
    f.read_exact(&mut slice).unwrap();
    assert_eq!(&slice, b"ab");
    drop(f);
    assert_eq!(serve.join().unwrap(), 2);
    let deadline = Instant::now() + Duration::from_secs(5);
    while helper.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "helper did not exit after EOF");
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(helper.wait().unwrap().success());
    assert_eq!(
        home.path().metadata().unwrap().dev(),
        point.metadata().unwrap().dev()
    );
    assert!(fs::read_dir(point).unwrap().next().is_none());
}

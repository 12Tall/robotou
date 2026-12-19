use super::*;
use crate::live_ipc::{recv, send};

#[test]
fn owner_is_exclusive_and_the_pipe_is_profile_bound() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let endpoint = "folder-test-owner";
    let listener = listen(dir.path(), endpoint).unwrap();
    assert!(matches!(accept(&listener), Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    assert!(connect(other.path(), endpoint).is_err());
    let mut client = connect(dir.path(), endpoint).unwrap();
    let mut server = accept(&listener).unwrap();
    let duplicate = listen(dir.path(), endpoint)
        .err()
        .expect("second owner was admitted");
    assert_eq!(duplicate.kind(), io::ErrorKind::AddrInUse, "{duplicate:?}");
    assert!(security::verify_owner(client.file.as_raw_handle(), "wrong-account").is_err());
    let _second = connect(dir.path(), endpoint).unwrap();
    let _second_server = accept(&listener).unwrap();
    server
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    assert!(matches!(recv::<String>(&mut server), Err(e) if e.kind() == io::ErrorKind::TimedOut));
    configure(&server).unwrap();
    let writer = thread::spawn(move || {
        send(&mut client, &"界".repeat(100_000)).unwrap();
        recv::<u32>(&mut client).unwrap()
    });
    assert_eq!(recv::<String>(&mut server).unwrap(), "界".repeat(100_000));
    send(&mut server, &42_u32).unwrap();
    assert_eq!(writer.join().unwrap(), 42);
    assert!(recv::<String>(&mut server).is_err());
}

#[test]
fn private_bootstrap_checks_the_child_and_releases_the_endpoint() {
    const CHILD: &str = "ROBOTOU_TEST_PIPE_CHILD";
    let name = "folder-test-bootstrap";
    if let Some(path) = std::env::var_os(CHILD) {
        let mut stream = connect(Path::new(&path), name).unwrap();
        send(&mut stream, &"ready").unwrap();
        assert!(recv::<bool>(&mut stream).unwrap());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let listener = listen(dir.path(), name).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("live_ipc::windows::tests::private_bootstrap_checks_the_child_and_releases_the_endpoint")
        .arg("--exact").env(CHILD, dir.path()).spawn().unwrap();
    let mut server = accept_child(&listener, &mut child).unwrap();
    drop(listener);
    assert_eq!(recv::<String>(&mut server).unwrap(), "ready");
    send(&mut server, &true).unwrap();
    assert!(child.wait().unwrap().success());
    drop(server);
    listen(dir.path(), name).unwrap();
}

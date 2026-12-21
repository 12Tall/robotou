//! Exercise the detached Windows owner without a console. The PTY smoke test
//! separately checks interactive key translation and terminal restoration.
use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::time::Instant;

struct Process(std::process::Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn frame(stream: &mut ipc::Stream, event: Event) -> Frame {
    ipc::send(stream, &Some(event)).unwrap();
    ipc::recv(stream).unwrap()
}

fn first_frame(stream: &mut ipc::Stream) {
    assert!(matches!(ipc::recv::<Reply>(stream).unwrap(), Reply::Ready));
    assert!(
        matches!(frame(stream, Event::Resize(100, 32)), Frame::Paint(text) if text.contains("robotou") && text.contains("\x1b[2J"))
    );
}

#[test]
fn detached_owner_repaints_after_explicit_detach_and_pipe_loss() {
    const CHILD: &str = "ROBOTOU_TEST_DETACHED_PROCESS";
    const BOOTSTRAP: &str = "folder-test-display";
    if let Some(path) = std::env::var_os(CHILD) {
        let dir = PathBuf::from(path);
        let mut owner = Owner {
            socket: ipc::listen(&dir, ENDPOINT).unwrap(),
            initial: Some(ipc::connect(&dir, BOOTSTRAP).unwrap()),
        };
        owner
            .serve(&mut App::new_default(), &mut Desk::default())
            .unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let listener = ipc::listen(dir.path(), BOOTSTRAP).unwrap();
    let mut child = Process(owner_command().unwrap()
        .args(["--exact", "resident::windows_tests::detached_owner_repaints_after_explicit_detach_and_pipe_loss"])
        .env(CHILD, dir.path()).env(robotou_core::config::HOME_ENV, dir.path())
        .spawn().unwrap());
    let mut first = ipc::accept_child(&listener, &mut child.0).unwrap();
    drop(listener);
    first_frame(&mut first);
    let detach = Event::Key(KeyEvent::new(
        KeyCode::Char('d'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    ));
    assert!(matches!(frame(&mut first, detach), Frame::Detached));
    drop(first);
    let attach = || {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let mut status = ipc::connect(dir.path(), ENDPOINT).unwrap();
            ipc::send(&mut status, &Hello::Status).unwrap();
            let Reply::Status {
                attached,
                sessions,
                pid,
                ..
            } = ipc::recv(&mut status).unwrap()
            else {
                panic!("missing status")
            };
            assert_eq!(pid, child.0.id());
            assert_eq!(sessions, 1);
            if !attached {
                break;
            }
            assert!(Instant::now() < deadline, "lost client still attached");
        }
        let mut stream = ipc::connect(dir.path(), ENDPOINT).unwrap();
        ipc::send(&mut stream, &Hello::Attach).unwrap();
        first_frame(&mut stream);
        stream
    };
    drop(attach());
    let mut last = attach();
    let quit = Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
    assert!(matches!(frame(&mut last, quit), Frame::Paint(_)));
    let confirm = Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert!(matches!(frame(&mut last, confirm), Frame::Closed));
    assert!(child.0.wait().unwrap().success());
    assert!(ipc::connect(dir.path(), ENDPOINT).is_err());
}

//! A Linux one-shot wait on a data socket and a cancellation socket. Only the
//! test reactor waits in poll; the VM that yielded does not block on a read.
use super::*;
use std::io::{self, ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::Instant;

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn poll(fds: *mut PollFd, count: usize, timeout_ms: i32) -> i32;
}

#[derive(Debug, PartialEq)]
enum Wake {
    Byte(u8),
    Eof,
    Cancel,
    Timeout,
}

// One owner arbitrates all sources. An expired deadline wins, followed by
// cancellation, then data. Neither EOF nor a stale readiness hint is a byte.
fn wait(mut data: UnixStream, cancel: UnixStream, deadline: Instant) -> io::Result<Wake> {
    data.set_nonblocking(true)?;
    let mut fds = [&data, &cancel].map(|s| PollFd {
        fd: s.as_raw_fd(),
        events: 1,
        revents: 0,
    });
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(Wake::Timeout);
        }
        let ms = left.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
        // SAFETY: both owned sockets stay open and the two Linux pollfd
        // records are exclusively borrowed until this synchronous call returns.
        let n = unsafe { poll(fds.as_mut_ptr(), fds.len(), ms) };
        if n < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if n == 0 || Instant::now() >= deadline {
            continue;
        }
        if fds[1].revents != 0 {
            return Ok(Wake::Cancel);
        }
        let mut byte = [0];
        match data.read(&mut byte) {
            Ok(0) => return Ok(Wake::Eof),
            Ok(_) => return Ok(Wake::Byte(byte[0])),
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

#[test]
fn only_data_resumes_the_suspended_vm() {
    let dir = Fixture::new();
    let path = dir.write(
        "task.jx",
        "fn work(){let x=42; yieldNow(); print(x); return 0}",
    );
    let file = FileSource::open(&path).unwrap();
    for expected in [Wake::Byte(1), Wake::Cancel, Wake::Timeout, Wake::Eof] {
        let mut owner = Worker::new(&file);
        let task = owner.step(None).unwrap().unwrap();
        let (data, mut writer) = UnixStream::pair().unwrap();
        let (cancel, mut stop) = UnixStream::pair().unwrap();
        let mut deadline = Instant::now() + Duration::from_secs(5);
        match expected {
            Wake::Byte(_) => writer.write_all(&[1]).unwrap(),
            Wake::Cancel => {
                writer.write_all(&[1]).unwrap();
                stop.write_all(&[1]).unwrap();
            }
            Wake::Timeout => deadline = Instant::now() + Duration::from_millis(2),
            Wake::Eof => drop(writer),
        }
        let event = wait(data, cancel, deadline).unwrap();
        assert_eq!(event, expected);
        if let Wake::Byte(_) = event {
            assert!(owner.step(Some(task)).unwrap().is_none());
            assert_eq!(owner.output, b"42\n");
        } else {
            drop(task);
            assert!(owner.output.is_empty());
        }
    }
}

#[test]
fn competing_wakes_consume_the_continuation_once() {
    let dir = Fixture::new();
    let file =
        &FileSource::open(&dir.write("task.jx", "fn work(){yieldNow(); print(1); return 0}"))
            .unwrap();
    let mut owner = Worker::new(file);
    for i in 0..64 {
        let task = owner.step(None).unwrap().unwrap();
        let (data, mut writer) = UnixStream::pair().unwrap();
        let (cancel, mut stop) = UnixStream::pair().unwrap();
        let deadline =
            Instant::now() + Duration::from_micros(if i % 2 == 0 { 100 } else { 500_000 });
        let before = owner.output.len();
        thread::scope(|scope| {
            let reactor = scope.spawn(move || {
                let event = wait(data, cancel, deadline).unwrap();
                // Ownership, not a shared 'ready' bit, prevents duplicate dispatch.
                match event {
                    Wake::Byte(1) => Some(task),
                    Wake::Cancel | Wake::Timeout => None,
                    other => panic!("unexpected event {other:?}"),
                }
            });
            scope.spawn(move || {
                let _ = stop.write_all(&[1]);
            });
            let _ = writer.write_all(&[1]);
            if let Some(task) = reactor.join().unwrap() {
                assert!(owner.step(Some(task)).unwrap().is_none());
                assert_eq!(&owner.output[before..], b"1\n");
            } else {
                assert_eq!(owner.output.len(), before);
            }
        });
    }
}

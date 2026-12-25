use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use super::*;
use crate::client::{classify_reply, hand_on as deliver_raw, Client, ReplyWaiter};
use crate::proto::{read_frame, write_frame, Kind, Op, Reply, Welcome, VERSION};

#[derive(Clone)]
struct FakeClock {
    base: Instant,
    nanos: Arc<AtomicU64>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            nanos: Arc::new(AtomicU64::new(0)),
        }
    }

    fn now(&self) -> Instant {
        self.base + Duration::from_nanos(self.nanos.load(Ordering::SeqCst))
    }

    fn advance_without_wake(&self, duration: Duration) {
        self.nanos.fetch_add(
            u64::try_from(duration.as_nanos()).unwrap(),
            Ordering::SeqCst,
        );
    }

    fn wake(&self, client: &Client) {
        client
            .shared
            .deadline_lane()
            .expect("deadline lane started")
            .wake_for_test();
    }

    fn advance(&self, duration: Duration, client: &Client) {
        self.advance_without_wake(duration);
        self.wake(client);
    }
}

fn hand_on(shared: &crate::client::Shared, reply: Reply) {
    let encoded_len = serde_json::to_vec(&reply).unwrap().len();
    deliver_raw(shared, reply, encoded_len);
}

fn welcome() -> Welcome {
    Welcome {
        commit: None,
        can: Vec::new(),
        version: VERSION,
        server: String::new(),
        error: None,
        info: None,
    }
}

fn runtime(clock: &FakeClock, workers: Arc<AtomicUsize>) -> DeadlineRuntime {
    let clock = clock.clone();
    DeadlineRuntime::testing(
        Arc::new(move || clock.now()),
        Arc::new(move |_| {
            workers.fetch_add(1, Ordering::SeqCst);
        }),
    )
}

fn pipe_client(
    clock: &FakeClock,
    workers: Arc<AtomicUsize>,
) -> (Client, std::io::PipeReader, std::io::PipeWriter) {
    let (server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(client_out),
        welcome(),
        None,
        runtime(clock, workers),
    );
    (client, server_in, server_out)
}

fn wait_workers(workers: &AtomicUsize, wanted: usize) {
    wait_until("workers did not reach the expected count", || {
        workers.load(Ordering::SeqCst) == wanted
    });
}

fn wait_until(message: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !ready() {
        assert!(Instant::now() < deadline, "{message}");
        std::thread::yield_now();
    }
}

fn lane(client: &Client) -> Arc<DeadlineLane> {
    client
        .shared
        .deadline_lane()
        .expect("deadline lane started")
}

struct ReleaseOnDrop(Option<std::sync::mpsc::SyncSender<()>>);

struct ObservedReleaseOnDrop {
    release: Option<std::sync::mpsc::SyncSender<()>>,
    observed: Option<std::sync::mpsc::SyncSender<()>>,
}

impl Drop for ObservedReleaseOnDrop {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
        if let Some(observed) = self.observed.take() {
            let _ = observed.send(());
        }
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            let _ = release.send(());
        }
    }
}

#[test]
fn success_registers_before_send_and_delivers_once() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, mut server_in, mut server_out) = pipe_client(&clock, Arc::clone(&workers));
    assert_eq!(
        workers.load(Ordering::SeqCst),
        0,
        "ordinary clients start no lane workers"
    );

    let deadline = clock.now() + Duration::from_secs(10);
    let ticket = client.request_deadline(Op::Info, deadline).unwrap();
    wait_workers(&workers, 2);
    let frame = read_frame(&mut server_in).unwrap().unwrap();
    let request: crate::proto::Request = frame.parse().unwrap();
    assert!(matches!(
        client.shared.replies.lock().unwrap().get(&request.id),
        Some(ReplyWaiter::Deadline(_))
    ));
    write_frame(
        &mut server_out,
        &crate::proto::Frame::json(Kind::Reply, &Reply::ok(request.id, 42)),
    )
    .unwrap();
    assert_eq!(ticket.wait().unwrap(), serde_json::json!(42));
    assert!(client.shared.replies.lock().unwrap().is_empty());
    // A consumed ticket has one result only (covered through the mutable polling API separately).
    let mut second = client
        .request_deadline(Op::Metrics, clock.now() + Duration::from_secs(10))
        .unwrap();
    let request: crate::proto::Request = read_frame(&mut server_in)
        .unwrap()
        .unwrap()
        .parse()
        .unwrap();
    hand_on(&client.shared, Reply::ok(request.id, 7));
    assert_eq!(second.try_result().unwrap().unwrap(), serde_json::json!(7));
    assert!(second.try_result().is_none());
}

#[test]
fn before_send_expiry_and_cancel_never_reach_the_wire() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let written = Arc::new(AtomicUsize::new(0));
    let (client_in, _server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(CountingWriter(Arc::clone(&written))),
        welcome(),
        None,
        runtime(&clock, Arc::clone(&workers)),
    );
    let writer = client.shared.writer.lock().unwrap();
    let deadline = clock.now() + Duration::from_secs(1);
    let ticket = client.request_deadline(Op::Info, deadline).unwrap();
    wait_until("expired request sender was not selected", || {
        lane(&client).counts().2 == Some(ticket.state.id)
    });
    clock.advance(Duration::from_secs(1), &client);
    assert_eq!(ticket.wait().unwrap_err().kind(), io::ErrorKind::TimedOut);
    drop(writer);
    wait_until("expired request sender had not recovered", || {
        lane(&client).counts().2.is_none()
    });
    assert_eq!(written.load(Ordering::SeqCst), 0);

    let writer = client.shared.writer.lock().unwrap();
    let mut canceled = client
        .request_deadline(Op::Metrics, clock.now() + Duration::from_secs(5))
        .unwrap();
    wait_until("canceled request sender was not selected", || {
        lane(&client).counts().2 == Some(canceled.state.id)
    });
    canceled.cancel();
    assert_eq!(
        canceled.wait().unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    drop(writer);
    wait_until("canceled request sender had not recovered", || {
        lane(&client).counts().2.is_none()
    });
    assert_eq!(written.load(Ordering::SeqCst), 0);
}

struct GateWriter {
    started: Option<std::sync::mpsc::SyncSender<()>>,
    release: std::sync::mpsc::Receiver<()>,
}

struct CountingWriter(Arc<AtomicUsize>);

impl Write for CountingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.fetch_add(bytes.len(), Ordering::SeqCst);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Write for GateWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(started) = self.started.take() {
            let _ = started.send(());
            let _ = self.release.recv();
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FlushGateWriter {
    flushed: Option<std::sync::mpsc::SyncSender<()>>,
    release: std::sync::mpsc::Receiver<()>,
}

struct FailingFlushWriter {
    flushed: Option<std::sync::mpsc::SyncSender<()>>,
    release: std::sync::mpsc::Receiver<()>,
}

impl Write for FlushGateWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(flushed) = self.flushed.take() {
            let _ = flushed.send(());
            let _ = self.release.recv();
        }
        Ok(())
    }
}

impl Write for FailingFlushWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(flushed) = self.flushed.take() {
            let _ = flushed.send(());
            let _ = self.release.recv();
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "fixture failure"));
        }
        Ok(())
    }
}

#[test]
fn blocked_write_expires_without_unlocking_and_lane_recovers() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client_in, _server_out) = std::io::pipe().unwrap();
    let (started_tx, started_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(GateWriter {
            started: Some(started_tx),
            release: release_rx,
        }),
        welcome(),
        None,
        runtime(&clock, Arc::clone(&workers)),
    );
    let ticket = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(1))
        .unwrap();
    let mut release = ReleaseOnDrop(Some(release_tx));
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    clock.advance(Duration::from_secs(1), &client);
    let until = Instant::now() + Duration::from_secs(2);
    while ticket.state.is_pending() {
        assert!(
            Instant::now() < until,
            "deadline worker did not expire the ticket"
        );
        std::thread::yield_now();
    }
    wait_until("expiry did not finish deregistration", || {
        client.shared.replies.lock().unwrap().is_empty()
    });
    let waiter_was_removed = true;
    assert_eq!(ticket.wait().unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert!(client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(2))
        .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock));
    wait_workers(&workers, 2);
    release.0.take().unwrap().send(()).unwrap();
    let lane = client.shared.deadline_lane().unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while lane.counts().3 {
        assert!(Instant::now() < until, "stalled lane did not recover");
        std::thread::yield_now();
    }
    assert!(
        waiter_was_removed,
        "expiry left its reply waiter registered"
    );
}

#[test]
fn release_guard_opens_writer_gate_before_unwind_teardown() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (started_tx, _started_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    let (released_tx, released_rx) = sync_channel(1);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (client_in, _server_out) = std::io::pipe().unwrap();
        let client = Client::start_with_deadline_runtime(
            Box::new(client_in),
            Box::new(GateWriter {
                started: Some(started_tx),
                release: release_rx,
            }),
            welcome(),
            None,
            runtime(&clock, workers),
        );
        let writer = client.shared.writer.lock().unwrap();
        let _release = ObservedReleaseOnDrop {
            release: Some(release_tx),
            observed: Some(released_tx),
        };
        let ticket = client
            .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
            .unwrap();
        assert!(ticket.state.is_pending());
        let _ = &writer;
        panic!("injected fixture failure");
    }));
    assert!(result.is_err());
    assert_eq!(released_rx.recv_timeout(Duration::from_secs(2)), Ok(()));
}

#[test]
fn reply_before_deadline_wins_but_reply_at_deadline_times_out() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, _server_in, _server_out) = pipe_client(&clock, workers);
    let mut before = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(2))
        .unwrap();
    let before_id = before.state.id;
    hand_on(&client.shared, Reply::ok(before_id, "before"));
    assert_eq!(
        before.try_result().unwrap().unwrap(),
        serde_json::json!("before")
    );

    let at = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(1))
        .unwrap();
    let at_id = at.state.id;
    let barrier = Arc::new(Barrier::new(2));
    let reply_barrier = Arc::clone(&barrier);
    let shared = Arc::clone(&client.shared);
    let reply = std::thread::spawn(move || {
        reply_barrier.wait();
        hand_on(&shared, Reply::ok(at_id, "sentinel-body"));
    });
    clock.advance_without_wake(Duration::from_secs(1));
    barrier.wait();
    reply.join().unwrap();
    assert_eq!(at.wait().unwrap_err().kind(), io::ErrorKind::TimedOut);
}

#[test]
fn drop_and_cancel_clear_waiters_and_queued_slots_without_io() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, mut server_in, _server_out) = pipe_client(&clock, workers);
    let writer = client.shared.writer.lock().unwrap();
    let ticket = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
        .unwrap();
    let id = ticket.state.id;
    drop(ticket);
    assert!(!client.shared.replies.lock().unwrap().contains_key(&id));
    assert_eq!(client.shared.deadline_lane().unwrap().counts().1, 0);
    drop(writer);
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_frame(&mut server_in));
    });
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn late_reply_isolated_and_opening_reply_creates_no_channel() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, _server_in, mut server_out) = pipe_client(&clock, workers);
    let (channel_tx, channel_rx) = channel();
    let window = Arc::new(crate::window::Window::default());
    client.shared.channels.lock().unwrap().insert(
        17,
        crate::client::ChannelEnd {
            tx: channel_tx,
            window,
        },
    );
    let a = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(1))
        .unwrap();
    let a_id = a.state.id;
    clock.advance(Duration::from_secs(1), &client);
    assert_eq!(a.wait().unwrap_err().kind(), io::ErrorKind::TimedOut);
    wait_until("expired request sender had not returned", || {
        lane(&client).counts().2.is_none()
    });
    let b = client
        .request_deadline(Op::Metrics, clock.now() + Duration::from_secs(2))
        .unwrap();
    let b_id = b.state.id;
    hand_on(&client.shared, Reply::ok(a_id, "late-a"));
    hand_on(&client.shared, Reply::ok(b_id, "b"));
    write_frame(
        &mut server_out,
        &crate::proto::Frame::data(17, b"still-live"),
    )
    .unwrap();
    assert_eq!(b.wait().unwrap(), serde_json::json!("b"));
    assert_eq!(
        channel_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        crate::client::ChannelEvent::Data(b"still-live".to_vec())
    );
    assert!(!client.is_closed());

    let opening = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(2))
        .unwrap();
    let opening_id = opening.state.id;
    hand_on(
        &client.shared,
        Reply::ok(opening_id, serde_json::json!({"channel": 91})),
    );
    assert_eq!(
        opening.wait().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(!client.shared.channels.lock().unwrap().contains_key(&91));
    assert!(!client.shared.opened.lock().unwrap().contains_key(&91));
}

#[test]
fn multipart_cleanup_and_limit_do_not_affect_legacy_limit() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, _server_in, mut server_out) = pipe_client(&clock, workers);
    let ticket = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(1))
        .unwrap();
    let id = ticket.state.id;
    write_frame(
        &mut server_out,
        &crate::proto::Frame::part(id, false, b"{\"id\":"),
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while client.shared.partial_replies.bytes() == 0 {
        assert!(Instant::now() < until, "partial reply was not retained");
        std::thread::yield_now();
    }
    clock.advance(Duration::from_secs(1), &client);
    assert_eq!(ticket.wait().unwrap_err().kind(), io::ErrorKind::TimedOut);
    let until = Instant::now() + Duration::from_secs(2);
    while client.shared.partial_replies.bytes() != 0 {
        assert!(
            Instant::now() < until,
            "expired partial reply was not reclaimed"
        );
        std::thread::yield_now();
    }
    wait_until("expired request sender had not recovered", || {
        lane(&client).counts().2.is_none()
    });
    let peak_before_late = client.shared.partial_replies.peak();
    write_frame(
        &mut server_out,
        &crate::proto::Frame::part(id, false, &[b'x'; 1024]),
    )
    .unwrap();
    let after_late = client
        .request_deadline(Op::Metrics, clock.now() + Duration::from_secs(2))
        .unwrap();
    write_frame(
        &mut server_out,
        &crate::proto::Frame::json(Kind::Reply, &Reply::ok(after_late.state.id, "after-late")),
    )
    .unwrap();
    assert_eq!(after_late.wait().unwrap(), serde_json::json!("after-late"));
    let lane = client.shared.deadline_lane().unwrap();
    assert_eq!(lane.counts().0, 0);
    assert_eq!(client.shared.partial_replies.bytes(), 0);
    assert_eq!(
        client.shared.partial_replies.peak(),
        peak_before_late,
        "a late part recreated partial-reply storage"
    );

    let oversized = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(2))
        .unwrap();
    let id = oversized.state.id;
    for _ in 0..65 {
        write_frame(
            &mut server_out,
            &crate::proto::Frame::part(id, false, &[b'x'; 1024]),
        )
        .unwrap();
    }
    assert_eq!(
        oversized.wait().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    let direct = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(2))
        .unwrap();
    hand_on(
        &client.shared,
        Reply::ok(direct.state.id, "z".repeat(MAX_DEADLINE_REPLY)),
    );
    assert_eq!(
        direct.wait().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    let malformed = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(2))
        .unwrap();
    write_frame(
        &mut server_out,
        &crate::proto::Frame::new(
            Kind::Reply,
            format!(r#"{{"id":{},"error":"not-an-object"}}"#, malformed.state.id).into_bytes(),
        ),
    )
    .unwrap();
    assert_eq!(
        malformed.wait().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    let legacy_clock = FakeClock::new();
    let (legacy, mut legacy_in, mut legacy_out) =
        pipe_client(&legacy_clock, Arc::new(AtomicUsize::new(0)));
    let (result_tx, result_rx) = channel();
    std::thread::spawn(move || {
        let _ = result_tx.send(legacy.request(Op::Info));
    });
    let request: crate::proto::Request = read_frame(&mut legacy_in)
        .unwrap()
        .unwrap()
        .parse()
        .unwrap();
    let reply = serde_json::to_vec(&Reply::ok(request.id, "y".repeat(70 * 1024))).unwrap();
    for (index, bytes) in reply.chunks(16 * 1024).enumerate() {
        write_frame(
            &mut legacy_out,
            &crate::proto::Frame::part(request.id, (index + 1) * 16 * 1024 >= reply.len(), bytes),
        )
        .unwrap();
    }
    assert_eq!(
        result_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap()
            .as_str()
            .unwrap()
            .len(),
        70 * 1024
    );
}

#[test]
fn completed_legacy_waiter_purges_and_never_regrows_its_partial_body() {
    let clock = FakeClock::new();
    let (client, mut server_in, mut server_out) =
        pipe_client(&clock, Arc::new(AtomicUsize::new(0)));
    let requester = client.clone();
    let (result_tx, result_rx) = sync_channel(1);
    std::thread::spawn(move || {
        let _ = result_tx.send(requester.request(Op::Info));
    });
    let request: crate::proto::Request = read_frame(&mut server_in)
        .unwrap()
        .unwrap()
        .parse()
        .unwrap();
    write_frame(
        &mut server_out,
        &Frame::part(request.id, false, b"abandoned-sentinel"),
    )
    .unwrap();
    wait_until("legacy partial was not retained", || {
        client.shared.partial_replies.bytes() != 0
    });
    write_frame(
        &mut server_out,
        &Frame::json(Kind::Reply, &Reply::ok(request.id, "complete-direct")),
    )
    .unwrap();
    assert_eq!(
        result_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap(),
        serde_json::json!("complete-direct")
    );
    wait_until("completed legacy partial was not purged", || {
        client.shared.partial_replies.bytes() == 0
    });
    let peak = client.shared.partial_replies.peak();
    write_frame(
        &mut server_out,
        &Frame::part(request.id, false, b"must-not-regrow"),
    )
    .unwrap();
    let live = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
        .unwrap();
    write_frame(
        &mut server_out,
        &Frame::json(Kind::Reply, &Reply::ok(live.state.id, "still-live")),
    )
    .unwrap();
    assert_eq!(live.wait().unwrap(), serde_json::json!("still-live"));
    assert_eq!(client.shared.partial_replies.bytes(), 0);
    assert_eq!(client.shared.partial_replies.peak(), peak);
}

#[test]
fn opening_ops_are_refused_before_wire_and_legacy_opening_order_remains() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, _server_in, _server_out) = pipe_client(&clock, Arc::clone(&workers));
    let attach = Op::Attach {
        name: "secret-name".into(),
        cwd: "secret-path".into(),
        shell: String::new(),
        rows: 24,
        cols: 80,
        environment: None,
        attachment: None,
        integration: None,
        subscribe_integration: false,
        agent_checkpoint: false,
        workspace_root: None,
    };
    let error = client
        .request_deadline(attach, clock.now() + Duration::from_secs(2))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(workers.load(Ordering::SeqCst), 0);
    assert!(client.shared.replies.lock().unwrap().is_empty());

    let (tx, rx) = channel();
    client
        .shared
        .replies
        .lock()
        .unwrap()
        .insert(77, ReplyWaiter::Legacy(tx));
    hand_on(
        &client.shared,
        Reply::ok(77, serde_json::json!({"channel": 9})),
    );
    assert!(client.shared.channels.lock().unwrap().contains_key(&9));
    assert_eq!(rx.recv().unwrap().opened(), vec![9]);
}

#[test]
fn client_over_starts_no_optional_workers_before_first_deadline_request() {
    let (mut server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, mut server_out) = std::io::pipe().unwrap();
    let (release_tx, release_rx) = channel();
    let peer = std::thread::spawn(move || {
        assert_eq!(
            read_frame(&mut server_in).unwrap().unwrap().kind,
            Kind::Hello
        );
        write_frame(
            &mut server_out,
            &crate::proto::Frame::json(Kind::Welcome, &welcome()),
        )
        .unwrap();
        let _ = release_rx.recv();
    });
    let client = Client::over(client_in, client_out).unwrap();
    assert!(client.shared.deadline_lane().is_none());
    release_tx.send(()).unwrap();
    peer.join().unwrap();
}

#[test]
fn old_v2_peer_needs_no_new_capability_or_operation() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, mut server_in, mut server_out) = pipe_client(&clock, workers);
    assert!(client.welcome().can.is_empty());
    let ticket = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(2))
        .unwrap();
    let frame = read_frame(&mut server_in).unwrap().unwrap();
    assert_eq!(frame.kind, Kind::Request);
    let request: crate::proto::Request = frame.parse().unwrap();
    assert!(matches!(request.op, Op::Info));
    write_frame(
        &mut server_out,
        &crate::proto::Frame::json(Kind::Reply, &Reply::ok(request.id, "old-v2")),
    )
    .unwrap();
    assert_eq!(ticket.wait().unwrap(), serde_json::json!("old-v2"));
}

#[test]
fn connection_end_wakes_deadline_and_legacy_waiters() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, _server_in, _server_out) = pipe_client(&clock, workers);
    let deadline = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
        .unwrap();
    let (tx, rx) = channel();
    client
        .shared
        .replies
        .lock()
        .unwrap()
        .insert(99, ReplyWaiter::Legacy(tx));
    client.shared.end();
    assert_eq!(
        deadline.wait().unwrap_err().kind(),
        io::ErrorKind::ConnectionAborted
    );
    assert!(rx.recv().is_err());
}

#[test]
fn exact_queue_live_worker_and_redaction_limits() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, _server_in, _server_out) = pipe_client(&clock, Arc::clone(&workers));
    let writer = client.shared.writer.lock().unwrap();
    let mut tickets = vec![client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(20))
        .unwrap()];
    let lane = client.shared.deadline_lane().unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while lane.counts().2.is_none() {
        assert!(
            Instant::now() < until,
            "sender did not take the active request"
        );
        std::thread::yield_now();
    }
    for _ in 0..MAX_QUEUED {
        tickets.push(
            client
                .request_deadline(Op::Info, clock.now() + Duration::from_secs(20))
                .unwrap(),
        );
    }
    assert_eq!(lane.counts().1, MAX_QUEUED);
    let error = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(20))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    for ticket in &mut tickets {
        ticket.cancel();
    }
    while tickets.len() < MAX_LIVE {
        let mut ticket = client
            .request_deadline(Op::Info, clock.now() + Duration::from_secs(20))
            .unwrap();
        ticket.cancel();
        tickets.push(ticket);
    }
    assert_eq!(client.shared.deadline_lane().unwrap().counts().0, MAX_LIVE);
    let error = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(20))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert!(!error.to_string().contains("payload-sentinel"));
    wait_workers(&workers, 2);
    drop(writer);
    drop(tickets);
}

#[test]
fn sender_post_lock_check_rejects_request_that_expired_while_waiting() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let sender_arrived = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (sender_tx, sender_rx) = sync_channel(1);
    let (sender_release_tx, sender_release_rx) = sync_channel(1);
    let sender_release_rx = Arc::new(Mutex::new(sender_release_rx));
    let (deadline_tx, deadline_rx) = sync_channel(1);
    let (deadline_release_tx, deadline_release_rx) = sync_channel(1);
    let deadline_release_rx = Arc::new(Mutex::new(deadline_release_rx));
    let (finished_tx, finished_rx) = sync_channel(1);
    let sender_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let deadline_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let arrived = Arc::clone(&sender_arrived);
    let sender_release = Arc::clone(&sender_release_rx);
    let sender_gate_once = Arc::clone(&sender_once);
    let deadline_arrived = Arc::clone(&sender_arrived);
    let deadline_release = Arc::clone(&deadline_release_rx);
    let deadline_gate_once = Arc::clone(&deadline_once);
    let runtime = runtime(&clock, Arc::clone(&workers))
        .with_hooks(
            Arc::new(|_| {}),
            Arc::new(move || {
                if !sender_gate_once.swap(true, Ordering::SeqCst) {
                    arrived.store(true, Ordering::SeqCst);
                    let _ = sender_tx.send(());
                    let _ = sender_release.lock().unwrap().recv();
                }
            }),
            Arc::new(move || {
                if deadline_arrived.load(Ordering::SeqCst)
                    && !deadline_gate_once.swap(true, Ordering::SeqCst)
                {
                    let _ = deadline_tx.send(());
                    let _ = deadline_release.lock().unwrap().recv();
                }
            }),
        )
        .with_sender_finished_hook(Arc::new(move || {
            let _ = finished_tx.send(());
        }));
    let writes = Arc::new(AtomicUsize::new(0));
    let (client_in, _server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(CountingWriter(Arc::clone(&writes))),
        welcome(),
        None,
        runtime,
    );
    let ticket = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(1))
        .unwrap();
    let sender_release = ReleaseOnDrop(Some(sender_release_tx));
    let deadline_release = ReleaseOnDrop(Some(deadline_release_tx));
    sender_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    lane(&client).wake_for_test();
    deadline_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    clock.advance_without_wake(Duration::from_secs(1));
    drop(sender_release);
    finished_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    drop(deadline_release);
    assert_eq!(ticket.wait().unwrap_err().kind(), io::ErrorKind::TimedOut);
}

#[test]
fn equality_is_rejected_by_reply_validation_before_deadline_worker_runs() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let exits = Arc::new(AtomicUsize::new(0));
    let exited = Arc::clone(&exits);
    let runtime = runtime(&clock, workers).with_hooks(
        Arc::new(move |_| {
            exited.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(|| {}),
        Arc::new(|| {}),
    );
    let (server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(client_out),
        welcome(),
        None,
        runtime,
    );
    let ticket = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(1))
        .unwrap();
    lane(&client).stop();
    wait_until(
        "deadline workers did not park before equality reply",
        || exits.load(Ordering::SeqCst) == 2,
    );
    clock.advance_without_wake(Duration::from_secs(1));
    hand_on(&client.shared, Reply::ok(ticket.state.id, "must-not-win"));
    assert_eq!(ticket.wait().unwrap_err().kind(), io::ErrorKind::TimedOut);
    drop((server_in, server_out));
}

#[test]
fn deadline_wait_rechecks_predicate_without_lost_wake() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (waiting_tx, waiting_rx) = sync_channel(1);
    let (parked_tx, parked_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    let release_rx = Arc::new(Mutex::new(release_rx));
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wait_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let park_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wait_gate_once = Arc::clone(&wait_once);
    let park_armed = Arc::clone(&armed);
    let park_gate_once = Arc::clone(&park_once);
    let hook_release = Arc::clone(&release_rx);
    let runtime = runtime(&clock, Arc::clone(&workers))
        .with_hooks(
            Arc::new(|_| {}),
            Arc::new(|| {}),
            Arc::new(move || {
                if !wait_gate_once.swap(true, Ordering::SeqCst) {
                    let _ = waiting_tx.send(());
                }
            }),
        )
        .with_deadline_after_wake_hook(Arc::new(move || {
            if park_armed.load(Ordering::SeqCst) && !park_gate_once.swap(true, Ordering::SeqCst) {
                let _ = parked_tx.send(());
                let _ = hook_release.lock().unwrap().recv();
            }
        }));
    let (server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, _server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(client_out),
        welcome(),
        None,
        runtime,
    );
    let writer = client.shared.writer.lock().unwrap();
    let _seed = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(10))
        .unwrap();
    let release = ReleaseOnDrop(Some(release_tx));
    waiting_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    armed.store(true, Ordering::SeqCst);
    let deadline = clock.now() + Duration::from_secs(1);
    let ticket = client.request_deadline(Op::Metrics, deadline).unwrap();
    let ticket_id = ticket.state.id;
    parked_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    clock.advance_without_wake(Duration::from_secs(1));
    drop(release);
    wait_until(
        "only the deadline worker could not expire the admitted ticket",
        || !ticket.state.is_pending(),
    );
    assert_eq!(ticket.wait().unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert!(!client
        .shared
        .replies
        .lock()
        .unwrap()
        .contains_key(&ticket_id));
    drop(writer);
    drop(server_in);
}

#[test]
fn lane_lifecycle_end_and_initialization_races_do_not_leak_workers() {
    let clock = FakeClock::new();
    let starts = Arc::new(AtomicUsize::new(0));
    let exits = Arc::new(AtomicUsize::new(0));
    let exited = Arc::clone(&exits);
    let ended_runtime = runtime(&clock, Arc::clone(&starts)).with_hooks(
        Arc::new(move |_| {
            exited.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(|| {}),
        Arc::new(|| {}),
    );
    let (server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, _server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(client_out),
        welcome(),
        None,
        ended_runtime,
    );
    client.shared.end();
    for _ in 0..20 {
        assert_eq!(
            client
                .request_deadline(Op::Info, clock.now() + Duration::from_secs(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::ConnectionAborted
        );
    }
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(exits.load(Ordering::SeqCst), 0);
    drop(server_in);

    let starts = Arc::new(AtomicUsize::new(0));
    let exits = Arc::new(AtomicUsize::new(0));
    let exited = Arc::clone(&exits);
    let runtime = runtime(&clock, Arc::clone(&starts)).with_hooks(
        Arc::new(move |_| {
            exited.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(|| {}),
        Arc::new(|| {}),
    );
    let (_server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, _server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(client_out),
        welcome(),
        None,
        runtime,
    );
    let race = Arc::new(Barrier::new(3));
    let requester = client.clone();
    let request_race = Arc::clone(&race);
    let deadline = clock.now() + Duration::from_secs(5);
    let request = std::thread::spawn(move || {
        request_race.wait();
        requester.request_deadline(Op::Info, deadline)
    });
    let ender = Arc::clone(&client.shared);
    let end_race = Arc::clone(&race);
    let end = std::thread::spawn(move || {
        end_race.wait();
        ender.end();
    });
    race.wait();
    drop(request.join().unwrap());
    end.join().unwrap();
    wait_until("started workers did not exit after racing end", || {
        exits.load(Ordering::SeqCst) == starts.load(Ordering::SeqCst)
    });
    assert!(matches!(starts.load(Ordering::SeqCst), 0 | 2));
}

#[test]
fn successful_retained_tickets_release_reply_bodies_before_capacity() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, _server_in, _server_out) = pipe_client(&clock, workers);
    let mut retained = Vec::new();
    for index in 0..(MAX_LIVE * 3) {
        let mut ticket = client
            .request_deadline(Op::Info, clock.now() + Duration::from_secs(20))
            .unwrap();
        hand_on(
            &client.shared,
            Reply::ok(ticket.state.id, format!("payload-sentinel-{index}")),
        );
        assert!(ticket.try_result().unwrap().is_ok());
        assert_eq!(client.shared.deadline_runtime.retained_reply_bodies(), 0);
        retained.push(ticket);
    }
    assert_eq!(lane(&client).counts().0, 0);
    assert_eq!(client.shared.deadline_runtime.retained_reply_bodies(), 0);
    assert!(!format!("{:?}", retained[0]).contains("payload-sentinel"));
}

#[test]
fn successful_unconsumed_results_fill_live_capacity_and_redact_payloads() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, _server_in, _server_out) = pipe_client(&clock, workers);
    let sentinel = "live-payload-sentinel";
    let mut tickets = Vec::new();
    for _ in 0..MAX_LIVE {
        let ticket = client
            .request_deadline(Op::Info, clock.now() + Duration::from_secs(20))
            .unwrap();
        hand_on(&client.shared, Reply::ok(ticket.state.id, sentinel));
        wait_until("sender did not release a successful request", || {
            let counts = lane(&client).counts();
            counts.1 == 0 && counts.2.is_none()
        });
        tickets.push(ticket);
    }
    assert_eq!(lane(&client).counts().0, MAX_LIVE);
    assert_eq!(
        client.shared.deadline_runtime.retained_reply_bodies(),
        MAX_LIVE
    );
    assert!(!format!("{:?}", tickets[0]).contains(sentinel));
    let full = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(20))
        .unwrap_err();
    assert_eq!(full.kind(), io::ErrorKind::WouldBlock);
    assert!(!full.to_string().contains(sentinel));

    let input_sentinel = "generated-error-input-sentinel";
    let refused = client
        .request_deadline(
            Op::Attach {
                name: input_sentinel.into(),
                cwd: input_sentinel.into(),
                shell: String::new(),
                rows: 24,
                cols: 80,
                environment: None,
                attachment: None,
                integration: None,
                subscribe_integration: false,
                agent_checkpoint: false,
                workspace_root: None,
            },
            clock.now() + Duration::from_secs(20),
        )
        .unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
    assert!(!refused.to_string().contains(input_sentinel));
    drop(tickets);
}

#[test]
fn active_flush_stalls_lane_after_cancel_drop_or_reply() {
    enum Finish {
        Cancel,
        Drop,
        Reply,
    }
    for finish in [Finish::Cancel, Finish::Drop, Finish::Reply] {
        let clock = FakeClock::new();
        let workers = Arc::new(AtomicUsize::new(0));
        let (client_in, _server_out) = std::io::pipe().unwrap();
        let (flushed_tx, flushed_rx) = sync_channel(1);
        let (release_tx, release_rx) = sync_channel(1);
        let client = Client::start_with_deadline_runtime(
            Box::new(client_in),
            Box::new(FlushGateWriter {
                flushed: Some(flushed_tx),
                release: release_rx,
            }),
            welcome(),
            None,
            runtime(&clock, workers),
        );
        let deadline = clock.now() + Duration::from_secs(1);
        let mut ticket = Some(client.request_deadline(Op::Info, deadline).unwrap());
        let id = ticket.as_ref().unwrap().state.id;
        let mut release = ReleaseOnDrop(Some(release_tx));
        flushed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        match finish {
            Finish::Cancel => ticket.as_mut().unwrap().cancel(),
            Finish::Drop => drop(ticket.take()),
            Finish::Reply => hand_on(&client.shared, Reply::ok(id, "received")),
        }
        clock.advance(Duration::from_secs(1), &client);
        wait_until("active send did not stall the lane", || {
            lane(&client).counts().3
        });
        assert_eq!(
            client
                .request_deadline(Op::Metrics, clock.now() + Duration::from_secs(2))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        release.0.take().unwrap().send(()).unwrap();
        wait_until("lane did not recover after flush", || {
            !lane(&client).counts().3
        });
    }
}

#[test]
fn malformed_late_and_canceled_direct_replies_are_isolated() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, _server_in, mut server_out) = pipe_client(&clock, workers);
    let late = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(1))
        .unwrap();
    let late_id = late.state.id;
    clock.advance(Duration::from_secs(1), &client);
    assert_eq!(late.wait().unwrap_err().kind(), io::ErrorKind::TimedOut);
    wait_until("expired request sender had not recovered", || {
        lane(&client).counts().2.is_none()
    });
    write_frame(
        &mut server_out,
        &Frame::new(
            Kind::Reply,
            format!(r#"{{"id":{late_id},"error":"bad"}}"#).into_bytes(),
        ),
    )
    .unwrap();

    let mut canceled = client
        .request_deadline(Op::Metrics, clock.now() + Duration::from_secs(5))
        .unwrap();
    let canceled_id = canceled.state.id;
    canceled.cancel();
    drop(canceled);
    wait_until("canceled request sender had not recovered", || {
        lane(&client).counts().2.is_none()
    });
    write_frame(
        &mut server_out,
        &Frame::new(
            Kind::Reply,
            format!(r#"{{"id":{canceled_id},"error":"bad"}}"#).into_bytes(),
        ),
    )
    .unwrap();

    let mut live = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
        .unwrap();
    write_frame(
        &mut server_out,
        &Frame::json(Kind::Reply, &Reply::ok(live.state.id, "still-open")),
    )
    .unwrap();
    wait_until(
        "valid reply after malformed traffic was not delivered",
        || !live.state.is_pending() || client.is_closed(),
    );
    assert_eq!(
        live.try_result().unwrap().unwrap(),
        serde_json::json!("still-open")
    );
    assert!(!client.is_closed());
}

#[test]
fn cancellation_after_direct_owner_classification_during_validation_is_isolated() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (classified_tx, classified_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    let release_rx = Arc::new(Mutex::new(release_rx));
    let hook_release = Arc::clone(&release_rx);
    let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_once = Arc::clone(&once);
    let runtime = runtime(&clock, workers).with_reader_race_hooks(
        Arc::new(|| {}),
        Arc::new(|| {}),
        Arc::new(move || {
            if !hook_once.swap(true, Ordering::SeqCst) {
                let _ = classified_tx.send(());
                let _ = hook_release.lock().unwrap().recv();
            }
        }),
    );
    let (client_in, mut server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(io::sink()),
        welcome(),
        None,
        runtime,
    );
    let mut canceled = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
        .unwrap();
    let release = ReleaseOnDrop(Some(release_tx));
    write_frame(
        &mut server_out,
        &Frame::new(
            Kind::Reply,
            format!(r#"{{"id":{},"error":"bad"}}"#, canceled.state.id).into_bytes(),
        ),
    )
    .unwrap();
    classified_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    canceled.cancel();
    drop(release);
    assert_eq!(
        canceled.wait().unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    let live = client
        .request_deadline(Op::Metrics, clock.now() + Duration::from_secs(5))
        .unwrap();
    write_frame(
        &mut server_out,
        &Frame::json(Kind::Reply, &Reply::ok(live.state.id, "still-open")),
    )
    .unwrap();
    assert_eq!(live.wait().unwrap(), serde_json::json!("still-open"));
    assert!(!client.is_closed());
}

#[test]
fn cancellation_during_assembled_multipart_validation_is_isolated() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (validation_tx, validation_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    let release_rx = Arc::new(Mutex::new(release_rx));
    let hook_release = Arc::clone(&release_rx);
    let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_once = Arc::clone(&once);
    let runtime = runtime(&clock, workers).with_multipart_validation_hook(Arc::new(move || {
        if !hook_once.swap(true, Ordering::SeqCst) {
            let _ = validation_tx.send(());
            let _ = hook_release.lock().unwrap().recv();
        }
    }));
    let (client_in, mut server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(io::sink()),
        welcome(),
        None,
        runtime,
    );
    let mut canceled = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
        .unwrap();
    let canceled_id = canceled.state.id;
    let release = ReleaseOnDrop(Some(release_tx));
    write_frame(
        &mut server_out,
        &Frame::part(
            canceled_id,
            false,
            format!(r#"{{"id":{canceled_id},"error":"#).as_bytes(),
        ),
    )
    .unwrap();
    wait_until("multipart prefix was not retained", || {
        client.shared.partial_replies.bytes() != 0
    });
    write_frame(&mut server_out, &Frame::part(canceled_id, true, b"bad\"}")).unwrap();
    validation_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    canceled.cancel();
    drop(release);
    assert_eq!(
        canceled.wait().unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    wait_until("canceled multipart sender had not recovered", || {
        lane(&client).counts().2.is_none()
    });

    let mut malformed = client
        .request_deadline(Op::Metrics, clock.now() + Duration::from_secs(5))
        .unwrap();
    let malformed_id = malformed.state.id;
    let body = format!(r#"{{"id":{malformed_id},"error":"bad"}}"#);
    write_frame(
        &mut server_out,
        &Frame::part(malformed_id, true, body.as_bytes()),
    )
    .unwrap();
    wait_until("live malformed multipart reply was not rejected", || {
        !malformed.state.is_pending() || client.is_closed()
    });
    assert_eq!(
        malformed.try_result().unwrap().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    let live = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
        .unwrap();
    write_frame(
        &mut server_out,
        &Frame::json(Kind::Reply, &Reply::ok(live.state.id, "still-open")),
    )
    .unwrap();
    assert_eq!(live.wait().unwrap(), serde_json::json!("still-open"));
    assert!(!client.is_closed());
}

#[test]
fn multipart_envelope_mismatch_fails_deadline_owner_in_both_directions() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client, _server_in, mut server_out) = pipe_client(&clock, workers);

    let deadline = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
        .unwrap();
    let deadline_id = deadline.state.id;
    let (legacy_tx, legacy_rx) = channel();
    client
        .shared
        .replies
        .lock()
        .unwrap()
        .insert(500, ReplyWaiter::Legacy(legacy_tx));
    let body = serde_json::to_vec(&Reply::ok(500, "wrong-target")).unwrap();
    write_frame(&mut server_out, &Frame::part(deadline_id, true, &body)).unwrap();
    let mut deadline = deadline;
    wait_until("deadline envelope mismatch was not resolved", || {
        !deadline.state.is_pending()
    });
    assert_eq!(
        deadline.try_result().unwrap().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(legacy_rx.recv_timeout(Duration::from_millis(300)).is_err());

    let deadline = client
        .request_deadline(Op::Metrics, clock.now() + Duration::from_secs(5))
        .unwrap();
    let deadline_id = deadline.state.id;
    let (legacy_tx, legacy_rx) = channel();
    client
        .shared
        .replies
        .lock()
        .unwrap()
        .insert(501, ReplyWaiter::Legacy(legacy_tx));
    let body = serde_json::to_vec(&Reply::ok(deadline_id, "wrong-target")).unwrap();
    write_frame(&mut server_out, &Frame::part(501, true, &body)).unwrap();
    let mut deadline = deadline;
    wait_until("deadline reply mismatch was not resolved", || {
        !deadline.state.is_pending()
    });
    assert_eq!(
        deadline.try_result().unwrap().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(legacy_rx.recv_timeout(Duration::from_millis(300)).is_err());
    assert!(!client.is_closed());
}

#[test]
fn explicit_end_wakes_reader_and_purges_partial_body() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let waits = Arc::new(AtomicUsize::new(0));
    let wait_count = Arc::clone(&waits);
    let (parked_tx, parked_rx) = sync_channel(1);
    let runtime = runtime(&clock, workers).with_reader_wait_hook(Arc::new(move || {
        if wait_count.fetch_add(1, Ordering::SeqCst) == 1 {
            let _ = parked_tx.send(());
        }
    }));
    let (_server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, mut server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(client_out),
        welcome(),
        None,
        runtime,
    );
    let ticket = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
        .unwrap();
    write_frame(
        &mut server_out,
        &Frame::part(ticket.state.id, false, b"retained-part"),
    )
    .unwrap();
    wait_until("partial body was not retained", || {
        client.shared.partial_replies.bytes() != 0
    });
    parked_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    client.shutdown();
    wait_until("end did not purge partial body", || {
        client.shared.partial_replies.bytes() == 0
    });
    assert_eq!(
        ticket.wait().unwrap_err().kind(),
        io::ErrorKind::ConnectionAborted
    );
}

#[test]
fn reader_preserves_real_opening_reply_before_first_data_and_notify_is_nonopening() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (mut server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, mut server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(client_out),
        welcome(),
        None,
        runtime(&clock, workers),
    );
    let (release_tx, release_rx) = sync_channel(1);
    let peer = std::thread::spawn(move || {
        let mut next_request = || loop {
            let frame = read_frame(&mut server_in).unwrap().unwrap();
            if frame.kind == Kind::Request {
                break frame.parse::<crate::proto::Request>().unwrap();
            }
        };
        let attach = next_request();
        assert!(matches!(attach.op, Op::Attach { .. }));
        write_frame(
            &mut server_out,
            &Frame::json(
                Kind::Reply,
                &Reply::ok(attach.id, serde_json::json!({"channel": 70})),
            ),
        )
        .unwrap();
        write_frame(&mut server_out, &Frame::data(70, b"attach-first-data")).unwrap();

        let spawn = next_request();
        assert!(matches!(spawn.op, Op::Spawn { .. }));
        write_frame(
            &mut server_out,
            &Frame::json(
                Kind::Reply,
                &Reply::ok(spawn.id, serde_json::json!({"channel": 71, "stderr": 72})),
            ),
        )
        .unwrap();
        write_frame(&mut server_out, &Frame::data(71, b"spawn-first-data")).unwrap();

        let notify = next_request();
        assert!(matches!(notify.op, Op::Info));
        write_frame(
            &mut server_out,
            &Frame::json(
                Kind::Reply,
                &Reply::ok(notify.id, serde_json::json!({"channel": 99})),
            ),
        )
        .unwrap();
        write_frame(&mut server_out, &Frame::data(99, b"must-not-open")).unwrap();
        let info = next_request();
        assert!(matches!(info.op, Op::Info));
        write_frame(
            &mut server_out,
            &Frame::json(Kind::Reply, &Reply::ok(info.id, "notify-regression")),
        )
        .unwrap();
        let _ = release_rx.recv();
    });
    let release = ReleaseOnDrop(Some(release_tx));
    let attached = client.attach("session", ".", "sh", 24, 80).unwrap();
    assert_eq!(
        attached.next_timeout(Duration::from_secs(2)).unwrap(),
        Some(crate::client::Incoming::Output(
            b"attach-first-data".to_vec()
        ))
    );
    let process = client
        .spawn(&["program".into()], ".", &std::collections::BTreeMap::new())
        .unwrap();
    assert_eq!(
        process
            .channel
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        Some(crate::client::ChannelEvent::Data(
            b"spawn-first-data".to_vec()
        ))
    );
    client.notify(Op::Info).unwrap();
    assert_eq!(
        client.request(Op::Info).unwrap(),
        serde_json::json!("notify-regression")
    );
    assert!(!client.shared.channels.lock().unwrap().contains_key(&99));
    assert!(!client.shared.opened.lock().unwrap().contains_key(&99));
    drop(release);
    peer.join().unwrap();
}

#[test]
fn classification_and_admission_follow_one_lock_order() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (class_tx, class_rx) = sync_channel(1);
    let (class_release_tx, class_release_rx) = sync_channel(1);
    let class_release_rx = Arc::new(Mutex::new(class_release_rx));
    let (admit_tx, admit_rx) = sync_channel(1);
    let (admit_release_tx, admit_release_rx) = sync_channel(1);
    let admit_release_rx = Arc::new(Mutex::new(admit_release_rx));
    let class_armed = Arc::clone(&armed);
    let admit_armed = Arc::clone(&armed);
    let class_release = Arc::clone(&class_release_rx);
    let admit_release = Arc::clone(&admit_release_rx);
    let class_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let admit_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let class_gate_once = Arc::clone(&class_once);
    let admit_gate_once = Arc::clone(&admit_once);
    let runtime = runtime(&clock, workers).with_lock_order_hooks(
        Arc::new(move || {
            if admit_armed.load(Ordering::SeqCst) && !admit_gate_once.swap(true, Ordering::SeqCst) {
                let _ = admit_tx.send(());
                let _ = admit_release.lock().unwrap().recv();
            }
        }),
        Arc::new(move || {
            if class_armed.load(Ordering::SeqCst) && !class_gate_once.swap(true, Ordering::SeqCst) {
                let _ = class_tx.send(());
                let _ = class_release.lock().unwrap().recv();
            }
        }),
    );
    let (client_in, _server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(io::sink()),
        welcome(),
        None,
        runtime,
    );
    let mut old = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
        .unwrap();
    let old_id = old.state.id;
    old.cancel();
    drop(old);
    wait_until("old sender had not recovered", || {
        lane(&client).counts().2.is_none()
    });
    armed.store(true, Ordering::SeqCst);

    let class_release = ReleaseOnDrop(Some(class_release_tx));
    let admit_release = ReleaseOnDrop(Some(admit_release_tx));
    let (class_done_tx, class_done_rx) = sync_channel(1);
    let shared = Arc::clone(&client.shared);
    std::thread::spawn(move || {
        let _ = classify_reply(&shared, old_id);
        let _ = class_done_tx.send(());
    });
    class_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let (admit_done_tx, admit_done_rx) = sync_channel(1);
    let requester = client.clone();
    let deadline = clock.now() + Duration::from_secs(5);
    std::thread::spawn(move || {
        let _ = admit_done_tx.send(requester.request_deadline(Op::Metrics, deadline));
    });
    admit_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    drop(class_release);
    drop(admit_release);
    class_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let admitted = admit_done_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();

    let (ordinary_tx, ordinary_rx) = channel();
    client
        .shared
        .replies
        .lock()
        .unwrap()
        .insert(777, ReplyWaiter::Legacy(ordinary_tx));
    hand_on(&client.shared, Reply::ok(777, "unrelated"));
    assert_eq!(
        ordinary_rx.recv().unwrap().ok,
        Some(serde_json::json!("unrelated"))
    );
    drop(admitted);
}

#[test]
fn failed_write_published_between_end_observations_still_drains_frames() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (observed_tx, observed_rx) = sync_channel(1);
    let (release_tx, release_rx) = sync_channel(1);
    let release_rx = Arc::new(Mutex::new(release_rx));
    let release_hook = Arc::clone(&release_rx);
    let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_once = Arc::clone(&once);
    let runtime = runtime(&clock, workers).with_reader_race_hooks(
        Arc::new(move || {
            if !hook_once.swap(true, Ordering::SeqCst) {
                let _ = observed_tx.send(());
                let _ = release_hook.lock().unwrap().recv();
            }
        }),
        Arc::new(|| {}),
        Arc::new(|| {}),
    );
    let (client_in, mut server_out) = std::io::pipe().unwrap();
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(io::sink()),
        welcome(),
        None,
        runtime,
    );
    let release = ReleaseOnDrop(Some(release_tx));
    observed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let (reply_tx, reply_rx) = channel();
    client
        .shared
        .replies
        .lock()
        .unwrap()
        .insert(41, ReplyWaiter::Legacy(reply_tx));
    let (channel_tx, channel_rx) = channel();
    client.shared.channels.lock().unwrap().insert(
        42,
        crate::client::ChannelEnd {
            tx: channel_tx,
            window: Arc::new(crate::window::Window::default()),
        },
    );
    write_frame(
        &mut server_out,
        &Frame::json(Kind::Reply, &Reply::ok(41, "drained-reply")),
    )
    .unwrap();
    let closed = crate::proto::Closed::default();
    write_frame(&mut server_out, &Frame::close(42, &closed)).unwrap();
    client.shared.note_write_failed(Instant::now(), 0);
    drop(release);
    assert_eq!(
        reply_rx.recv_timeout(Duration::from_secs(2)).unwrap().ok,
        Some(serde_json::json!("drained-reply"))
    );
    assert_eq!(
        channel_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        crate::client::ChannelEvent::Closed(closed)
    );
    assert!(client.shared.deadline_lane().is_none());
}

#[test]
fn coalesced_deadline_wake_cannot_hide_write_failure_drain() {
    let clock = FakeClock::new();
    let workers = Arc::new(AtomicUsize::new(0));
    let (client_in, _server_out) = std::io::pipe().unwrap();
    let (flushed_tx, flushed_rx) = sync_channel(1);
    let (write_release_tx, write_release_rx) = sync_channel(1);
    let (wake_tx, wake_rx) = sync_channel(1);
    let (reader_release_tx, reader_release_rx) = sync_channel(1);
    let reader_release_rx = Arc::new(Mutex::new(reader_release_rx));
    let reader_release = Arc::clone(&reader_release_rx);
    let wake_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let once = Arc::clone(&wake_once);
    let runtime = runtime(&clock, workers).with_reader_race_hooks(
        Arc::new(|| {}),
        Arc::new(move || {
            if !once.swap(true, Ordering::SeqCst) {
                let _ = wake_tx.send(());
                let _ = reader_release.lock().unwrap().recv();
            }
        }),
        Arc::new(|| {}),
    );
    let client = Client::start_with_deadline_runtime(
        Box::new(client_in),
        Box::new(FailingFlushWriter {
            flushed: Some(flushed_tx),
            release: write_release_rx,
        }),
        welcome(),
        None,
        runtime,
    );
    let deadline = client
        .request_deadline(Op::Info, clock.now() + Duration::from_secs(5))
        .unwrap();
    let mut write_release = ReleaseOnDrop(Some(write_release_tx));
    let reader_release = ReleaseOnDrop(Some(reader_release_tx));
    flushed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let (legacy_tx, legacy_rx) = channel();
    client
        .shared
        .replies
        .lock()
        .unwrap()
        .insert(444, ReplyWaiter::Legacy(legacy_tx));
    let window = Arc::new(crate::window::Window::default());
    client.shared.channels.lock().unwrap().insert(
        88,
        crate::client::ChannelEnd {
            tx: channel().0,
            window: Arc::clone(&window),
        },
    );
    client.shared.wake_reader();
    wake_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    // Keep the one-slot queue occupied so the write-failure event itself is coalesced.
    client.shared.wake_reader();
    write_release.0.take().unwrap().send(()).unwrap();
    wait_until(
        "write failure flag was not published in the wake window",
        || client.shared.write_failed.load(Ordering::Acquire),
    );
    drop(reader_release);

    assert_eq!(
        deadline.wait().unwrap_err().kind(),
        io::ErrorKind::ConnectionAborted
    );
    assert!(matches!(
        legacy_rx.recv_timeout(Duration::from_secs(2)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    ));
    wait_until("write-failure drain did not close channel windows", || {
        window.is_closed()
    });
}

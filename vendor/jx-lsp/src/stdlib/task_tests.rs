use super::{resource::Buffer, task::Slot};
use std::sync::Barrier;
use std::thread;

fn payload(n: i32) -> Buffer {
    let b = Buffer::new(1).unwrap();
    b.acquire(true).unwrap().write(0, n).unwrap();
    b
}

#[test]
fn simultaneous_publishers_keep_the_rejected_allocation() {
    for _ in 0..32 {
        let q = Slot::default();
        let start = Barrier::new(2);
        let submit = |i| {
            let b = payload(i);
            start.wait();
            let t = q.submit(&b);
            match t.status() {
                "full" => assert_eq!(b.acquire(false).unwrap().read(0), Ok(i)),
                "queued" => assert_eq!(b.state(), "transferred"),
                other => panic!("unexpected status {other}"),
            }
            t
        };
        let (a, b) = thread::scope(|s| {
            let first = s.spawn(|| submit(1));
            let other = submit(2);
            (first.join().unwrap(), other)
        });
        let n = q
            .receive()
            .unwrap()
            .acquire(false)
            .unwrap()
            .read(0)
            .unwrap();
        assert!(matches!(
            (n, a.status(), b.status()),
            (1, "received", "full") | (2, "full", "received")
        ));
        assert!(!a.cancel() && !b.cancel());
    }
}

#[test]
fn receive_cancel_and_shutdown_have_one_winner() {
    for i in 0..64 {
        let q = Slot::default();
        let t = q.submit(&payload(i));
        let start = Barrier::new(3);
        let (value, cancelled) = thread::scope(|s| {
            let reader = s.spawn(|| {
                start.wait();
                q.receive()
                    .ok()
                    .map(|b| b.acquire(false).unwrap().read(0).unwrap())
            });
            let cancel = s.spawn(|| {
                start.wait();
                t.cancel()
            });
            start.wait();
            assert!(q.shutdown());
            (reader.join().unwrap(), cancel.join().unwrap())
        });
        match t.status() {
            "received" => assert_eq!((value, cancelled), (Some(i), false)),
            "cancelled" => assert_eq!((value, cancelled), (None, true)),
            "discarded" => assert_eq!((value, cancelled), (None, false)),
            other => panic!("nonterminal receipt {other}"),
        }
        assert!(!q.pending() && !t.cancel() && !q.shutdown());
    }
}

#[test]
fn shutdown_racing_publication_never_loses_rejected_data() {
    for i in 0..64 {
        let q = Slot::default();
        let start = Barrier::new(2);
        let b = payload(i);
        let t = thread::scope(|s| {
            s.spawn(|| {
                start.wait();
                q.shutdown()
            });
            start.wait();
            q.submit(&b)
        });
        match t.status() {
            "disconnected" => assert_eq!(b.acquire(false).unwrap().read(0), Ok(i)),
            "discarded" => assert_eq!(b.state(), "transferred"),
            status => panic!("unexpected status {status}"),
        }
        assert!(!q.pending() && !t.cancel());
    }
}

#[test]
fn losing_cancel_already_observes_last_endpoint_disposal() {
    for i in 0..64 {
        let q = Slot::default();
        let t = q.submit(&payload(i));
        let start = Barrier::new(2);
        thread::scope(|s| {
            s.spawn(|| {
                start.wait();
                drop(q);
            });
            start.wait();
            let expected = if t.cancel() { "cancelled" } else { "discarded" };
            assert_eq!(t.status(), expected);
        });
    }
}

#[test]
fn stale_cancellation_cannot_claim_a_reused_slot() {
    let q = Slot::default();
    let old = q.submit(&payload(1));
    let start = Barrier::new(2);
    thread::scope(|s| {
        let late = s.spawn(|| {
            start.wait();
            old.cancel()
        });
        start.wait();
        let received = q.receive().is_ok();
        let next = q.submit(&payload(2));
        assert_ne!(received, late.join().unwrap());
        assert_eq!(next.status(), "queued");
        assert_eq!(q.receive().unwrap().acquire(false).unwrap().read(0), Ok(2));
        assert_eq!(next.status(), "received");
    });
}

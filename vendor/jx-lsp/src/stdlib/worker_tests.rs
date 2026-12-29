use super::*;
use std::sync::{Barrier, atomic::AtomicBool};
use std::thread;

fn controlled(task: impl FnOnce(&AtomicU8) -> Outcome + Send + 'static) -> Work {
    let signal = Arc::new(AtomicU8::new(RUNNING));
    let flag = signal.clone();
    let thread = scheduling::spawn("controlled", move || run(flag, None, 1, task)).unwrap();
    Work(Rc::new(RefCell::new(Job {
        signal,
        control: Weak::new(),
        planned: None,
        thread: Some(thread),
        observer: None,
        loan: None,
        recycle: Recycle::default(),
        outcome: None,
    })))
}

#[test]
fn poll_does_not_join_a_worker_still_running_thread_local_destructors() {
    use std::sync::mpsc;
    struct Teardown(mpsc::Sender<()>, mpsc::Receiver<()>);
    impl Drop for Teardown {
        fn drop(&mut self) {
            self.0.send(()).unwrap();
            // A timeout makes an accidental blocking join a test failure,
            // not a deadlock in the harness.
            let _ = self.1.recv_timeout(Duration::from_secs(10));
        }
    }
    thread_local! {static END: RefCell<Option<Teardown>>=const {RefCell::new(None)};}
    let (ready, entered) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let work = controlled(move |_| {
        END.set(Some(Teardown(ready, gate)));
        Outcome::Completed(Some(vec![23]))
    });
    entered.recv().unwrap();
    let poll = work.join_for(0);
    let timed = work.join_for(2);
    let joined = work.joined();
    let _ = release.send(());
    assert_eq!(poll, Ok("timeout"));
    assert_eq!(timed, Ok("timeout"));
    assert!(!joined);
    assert_eq!(work.join_for(60_000), Ok("completed"));
    assert_eq!(
        work.result().unwrap().acquire(false).unwrap().read(0),
        Ok(23)
    );
}

#[test]
fn observer_rejects_a_late_notification_even_if_it_is_already_buffered() {
    let before = now().unwrap() - Duration::from_secs(1);
    let mut worker =
        Some(scheduling::spawn("observer", || Outcome::Completed(Some(vec![7]))).unwrap());
    let mut observer = Observer::launch(&mut worker).unwrap();
    observer.thread.take().unwrap().join().unwrap();
    assert!(observer.observe(before).unwrap().is_none());
    assert!(matches!(
        observer.observe(now().unwrap()).unwrap(),
        Some(Outcome::Completed(_))
    ));
}

#[test]
fn timed_out_wait_preserves_job_quota_and_result_until_real_join() {
    let mut group = Group::enter(false);
    let q = Slot::default();
    q.submit(&Buffer::new(1).unwrap());
    let gate = Arc::new(Barrier::new(2));
    let child = gate.clone();
    let work = start_map(&q, move |_| {
        child.wait();
        child.wait();
        Ok(37)
    })
    .unwrap();
    gate.wait();
    let alias = work.clone();
    let poll = alias.join_for(0);
    let timed = work.join_for(2);
    let joined = alias.joined();
    gate.wait();
    assert_eq!(poll, Ok("timeout"));
    assert_eq!(timed, Ok("timeout"));
    assert!(!joined);
    for _ in 1..LIMIT {
        q.submit(&Buffer::new(0).unwrap());
        start_scan(&q).unwrap();
    }
    let pending = q.submit(&Buffer::new(0).unwrap());
    assert_eq!(
        start_scan(&q).unwrap_err(),
        "worker limit exceeded (16 unjoined workers)"
    );
    assert_eq!(pending.status(), "queued");
    assert_eq!(alias.join_for(60_000), Ok("completed"));
    assert!(work.joined());
    assert_eq!(work.join_for(0), Ok("completed"));
    assert_eq!(
        work.result().unwrap().acquire(false).unwrap().read(0),
        Ok(37)
    );
    start_scan(&q).unwrap();
    group.finish(false).unwrap();
}

#[test]
fn timeout_does_not_hide_a_later_failure_or_release_a_committed_thread() {
    let gate = Arc::new(Barrier::new(2));
    let child = gate.clone();
    let work = controlled(move |_| {
        child.wait();
        child.wait();
        Outcome::Failed("late failure")
    });
    gate.wait();
    let poll = work.join_for(0);
    gate.wait();
    assert_eq!(poll, Ok("timeout"));
    assert_eq!(work.join_for(60_000), Err("late failure"));
    assert_eq!(work.join_for(0), Err("late failure"));
    assert_eq!(work.join_for(-1), Err("timeout must be non-negative"));
}

#[test]
fn deadline_and_group_stop_are_confirmed_only_after_the_worker_exits() {
    for fast in [false, true] {
        for expiry in [false, true] {
            let mut group = Group::enter(fast);
            let q = Slot::default();
            q.submit(&Buffer::new(1).unwrap());
            let gate = Arc::new(Barrier::new(2));
            let child = gate.clone();
            let work = start_map(&q, move |_| {
                child.wait();
                child.wait();
                Err("late failure")
            })
            .unwrap();
            gate.wait();
            let timed = work.join_for(1);
            let watching = work.0.borrow().observer.is_some();
            let accepted = if expiry {
                set_deadline(0)
            } else {
                cancel_group()
            };
            let rejected = (cancel_group(), set_deadline(0), work.request_stop());
            let poll = work.join_for(0);
            let joined = work.joined();
            gate.wait();
            assert_eq!(timed, Ok("timeout"));
            assert!(watching);
            assert_eq!(accepted, Ok(true));
            assert_eq!(rejected, (Ok(false), Ok(false), false));
            assert_eq!(poll, Ok("timeout"));
            assert!(!joined);
            let cause = if expiry { DEADLINE_ERROR } else { CANCEL_ERROR };
            assert_eq!(group.finish(false).unwrap_err(), cause);
            assert!(work.0.borrow().observer.is_none());
            assert_eq!(
                work.join_for(0),
                Ok(if expiry { "expired" } else { "cancelled" })
            );
            assert_eq!(work.result().unwrap_err(), cause);
        }
    }
}

#[test]
fn inherited_deadline_is_absolute_and_applies_even_at_final_commit() {
    for fast in [true, false] {
        let mut outer = Group::enter(fast);
        assert_eq!(set_deadline(60_000), Ok(true));
        let parent = current().unwrap().lock().unwrap().deadline;
        let mut inner = Group::enter(!fast);
        let control = current().unwrap();
        assert_eq!(control.lock().unwrap().deadline, parent);
        assert_eq!(set_deadline(120_000), Ok(false));
        let q = Slot::default();
        q.submit(&Buffer::new(1).unwrap());
        let gate = Arc::new(Barrier::new(2));
        let child = gate.clone();
        let work = start_map(&q, move |_| {
            child.wait();
            child.wait();
            Ok(17)
        })
        .unwrap();
        gate.wait();
        // Force the clock boundary after the last chunk poll, without
        // notifying the thread. Final commit must recheck the deadline.
        control.lock().unwrap().deadline = Some(now().unwrap());
        gate.wait();
        assert_eq!(work.join(), Ok("expired"));
        assert_eq!(inner.finish(false).unwrap_err(), DEADLINE_ERROR);
        assert_eq!(current().unwrap().lock().unwrap().deadline, parent);
        outer.finish(false).unwrap();
    }
}

#[test]
fn deadline_does_not_rewrite_earlier_terminal_events() {
    let mut group = Group::enter(true);
    let q = Slot::default();
    q.submit(&Buffer::new(1).unwrap());
    let ok = start_map(&q, |_| Ok(9)).unwrap();
    assert_eq!(ok.join(), Ok("completed"));
    q.submit(&Buffer::new(1).unwrap());
    let failed = start_map(&q, |_| Err("earlier")).unwrap();
    assert_eq!(failed.join(), Err("earlier"));
    assert_eq!(set_deadline(0), Ok(false));
    assert_eq!(cancel_group(), Ok(false));
    assert_eq!(group.finish(false).unwrap_err(), "parallel: #2: earlier");
    assert_eq!(ok.result().unwrap().acquire(false).unwrap().read(0), Ok(9));
}

#[test]
fn distinct_worker_takes_the_original_allocation_and_checks_every_sum() {
    let mut data = vec![3, -1, 7, 0];
    let ptr = data.as_ptr();
    let work = Work::spawn(&mut data, None, 1, prefix()).unwrap();
    assert!(data.is_empty());
    assert_ne!(
        work.0.borrow().thread.as_ref().unwrap().thread().id(),
        thread::current().id()
    );
    assert!(!work.joined());
    assert_eq!(work.join(), Ok("completed"));
    assert!(work.joined());
    assert!(!work.request_stop());
    if let Some(Outcome::Completed(Some(v))) = &work.0.borrow().outcome {
        assert_eq!(v.as_ptr(), ptr);
        assert_eq!(v, &[3, 2, 9, 9]);
    } else {
        panic!("missing result");
    }
    let alias = work.clone();
    assert_eq!(
        work.result().unwrap().acquire(false).unwrap().read(2),
        Ok(9)
    );
    assert_eq!(alias.result().unwrap_err(), "worker result already taken");
    assert_eq!(alias.join(), Ok("completed"));
}

#[test]
fn cancellation_before_and_during_scan_never_returns_partial_storage() {
    for at in [0, 1, 3] {
        let gate = Arc::new(Barrier::new(2));
        let child = gate.clone();
        let work = controlled(move |signal| {
            let mut chunk = 0;
            transform(vec![1; 1024], signal, prefix(), || {
                if chunk == at {
                    child.wait();
                    child.wait();
                }
                chunk += 1;
            })
        });
        gate.wait();
        assert!(work.request_stop());
        assert!(!work.request_stop());
        assert!(!work.joined());
        gate.wait();
        assert_eq!(work.join(), Ok("cancelled"));
        assert_eq!(work.result().unwrap_err(), "worker was cancelled");
    }
}

#[test]
fn work_drop_requests_stop_and_waits_even_without_group_owner() {
    let done = Arc::new(AtomicBool::new(false));
    let child = done.clone();
    let work = controlled(move |signal| {
        while signal.load(Ordering::Acquire) != STOP {
            thread::yield_now();
        }
        child.store(true, Ordering::Release);
        Outcome::Cancelled
    });
    drop(work);
    assert!(done.load(Ordering::Acquire));
}

#[test]
fn accepted_stop_wins_over_a_subsequent_worker_panic() {
    let gate = Arc::new(Barrier::new(2));
    let child = gate.clone();
    let work = controlled(move |_| {
        child.wait();
        std::panic::resume_unwind(Box::new("test failure"))
    });
    assert!(work.request_stop());
    gate.wait();
    assert_eq!(work.join(), Ok("cancelled"));
    assert!(!work.request_stop());
    assert_eq!(work.join(), Ok("cancelled"));
    assert_eq!(work.result().unwrap_err(), "worker was cancelled");
}

#[test]
fn panic_is_observed_once_and_later_workers_are_still_joined() {
    let mut group = Group::enter(false);
    let failed = controlled(|_| std::panic::resume_unwind(Box::new("test failure")));
    while !failed.0.borrow().thread.as_ref().unwrap().is_finished() {
        thread::yield_now();
    }
    assert!(!failed.request_stop());
    GROUPS.with_borrow_mut(|stack| {
        let children = stack.last_mut().unwrap();
        children.launched = 1;
        children.active.push((1, failed.clone()));
    });
    let q = Slot::default();
    q.submit(&Buffer::new(1).unwrap());
    let ok = start_scan(&q).unwrap();
    assert_eq!(
        group.finish(false).unwrap_err(),
        "parallel all: #1: worker panicked"
    );
    assert!(ok.joined() && failed.joined());
    assert_eq!(failed.join(), Err("worker panicked"));
    assert_eq!(ok.join(), Ok("completed"));
}

#[test]
fn later_failure_interrupts_first_worker_before_parent_join_and_seals_admission() {
    for panic in [false, true] {
        let mut group = Group::enter(true);
        let q = Slot::default();
        q.submit(&Buffer::new(1).unwrap());
        let gate = Arc::new(Barrier::new(2));
        let child = gate.clone();
        let slow = start_map(&q, move |x| {
            child.wait();
            child.wait();
            Ok(x)
        })
        .unwrap();
        gate.wait();
        q.submit(&Buffer::new(1).unwrap());
        let bad = start_map(&q, move |_| {
            if panic {
                std::panic::resume_unwind(Box::new("test"));
            }
            Err("bad scalar")
        })
        .unwrap();
        while !bad.0.borrow().thread.as_ref().unwrap().is_finished() {
            thread::yield_now();
        }
        let stopped = slow.0.borrow().signal.load(Ordering::Acquire);
        gate.wait();
        assert_eq!(stopped, SIBLING_FAILED);
        assert!(!slow.joined() && !bad.joined());
        assert_eq!(slow.join(), Ok("cancelled"));
        let cause = if panic {
            "worker panicked"
        } else {
            "bad scalar"
        };
        assert_eq!(slow.result().unwrap_err(), cause);
        assert!(!slow.request_stop());
        let t = q.submit(&Buffer::new(1).unwrap());
        assert_eq!(start_scan(&q).unwrap_err(), cause);
        assert_eq!(t.status(), "queued");
        assert_eq!(
            group.finish(false).unwrap_err(),
            format!("parallel: #2: {cause}")
        );
        assert!(bad.joined());
        assert!(q.receive().is_ok());
    }
}

#[test]
fn fast_group_keeps_committed_siblings_and_does_not_cascade_explicit_stop() {
    let mut group = Group::enter(true);
    let q = Slot::default();
    q.submit(&Buffer::new(1).unwrap());
    let gate = Arc::new(Barrier::new(2));
    let child = gate.clone();
    let stopped = start_map(&q, move |_| {
        child.wait();
        child.wait();
        Err("too late")
    })
    .unwrap();
    gate.wait();
    assert!(stopped.request_stop());
    gate.wait();
    assert_eq!(stopped.join(), Ok("cancelled"));
    q.submit(&Buffer::new(1).unwrap());
    let completed = start_map(&q, |_| Ok(19)).unwrap();
    while !completed.0.borrow().thread.as_ref().unwrap().is_finished() {
        thread::yield_now();
    }
    q.submit(&Buffer::new(1).unwrap());
    let failed = start_map(&q, |_| Err("fault")).unwrap();
    assert_eq!(group.finish(false).unwrap_err(), "parallel: #3: fault");
    assert!(failed.joined());
    assert_eq!(
        completed.result().unwrap().acquire(false).unwrap().read(0),
        Ok(19)
    );
}

#[test]
fn latched_failure_beats_limit_and_does_not_take_pending_delivery() {
    let mut group = Group::enter(true);
    let q = Slot::default();
    for _ in 1..LIMIT {
        q.submit(&Buffer::new(0).unwrap());
        start_scan(&q).unwrap();
    }
    q.submit(&Buffer::new(1).unwrap());
    let bad = start_map(&q, |_| Err("original")).unwrap();
    while !bad.0.borrow().thread.as_ref().unwrap().is_finished() {
        thread::yield_now();
    }
    let t = q.submit(&Buffer::new(0).unwrap());
    assert_eq!(start_scan(&q).unwrap_err(), "original");
    assert_eq!(t.status(), "queued");
    assert_eq!(group.finish(false).unwrap_err(), "parallel: #16: original");
}

#[test]
fn explicit_stop_cannot_overtake_an_in_progress_failure_broadcast() {
    let mut group = Group::enter(true);
    let q = Slot::default();
    q.submit(&Buffer::new(1).unwrap());
    let gate = Arc::new(Barrier::new(2));
    let child = gate.clone();
    let work = start_map(&q, move |x| {
        child.wait();
        child.wait();
        Ok(x)
    })
    .unwrap();
    gate.wait();
    let latch = GROUPS.with_borrow(|groups| groups.last().unwrap().control.clone());
    // Inject a pause between recording the winner and signalling this
    // sibling. Don't rely on OS timing to hit the narrow broadcast window.
    latch.lock().unwrap().first = Some((2, "original"));
    let accepted = work.request_stop();
    latch.lock().unwrap().fail(2, "original");
    gate.wait();
    assert!(!accepted);
    assert_eq!(work.result().unwrap_err(), "original");
    assert_eq!(group.finish(false).unwrap_err(), "parallel: #2: original");
}

#[test]
fn simultaneous_fast_failures_publish_only_one_cause() {
    for _ in 0..64 {
        let mut group = Group::enter(true);
        let gate = Arc::new(Barrier::new(2));
        let q = Slot::default();
        q.submit(&Buffer::new(1).unwrap());
        let a = gate.clone();
        let first = start_map(&q, move |_| {
            a.wait();
            Err("one")
        })
        .unwrap();
        q.submit(&Buffer::new(1).unwrap());
        let second = start_map(&q, move |_| {
            gate.wait();
            Err("two")
        })
        .unwrap();
        let err = group.finish(false).unwrap_err();
        let expected = match err.as_str() {
            "parallel: #1: one" => (Err("one"), Ok("cancelled")),
            "parallel: #2: two" => (Ok("cancelled"), Err("two")),
            _ => panic!("unexpected cause {err}"),
        };
        assert_eq!((first.join(), second.join()), expected);
    }
}

#[test]
fn revised_deadline_at_chunk_boundary_stops_both_workers_before_cell_257() {
    for initial in [false, true] {
        let mut group = Group::enter(false);
        if initial {
            set_deadline(60000).unwrap();
        }
        let q = Slot::default();
        let mut workers = Vec::new();
        for _ in 0..2 {
            q.submit(&Buffer::new(513).unwrap());
            let (arrived, ready) = mpsc::channel();
            let (release, wait) = mpsc::channel();
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let w = start_map(&q, move |x| {
                if count.fetch_add(1, Ordering::Relaxed) == 255 {
                    arrived.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                Ok(x)
            })
            .unwrap();
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
            workers.push((w, release, calls));
        }
        let control = current().unwrap();
        let until = now().unwrap() + Duration::from_millis(20);
        assert!(control.lock().unwrap().shorten(until));
        // No parent poll after the deadline. First checkpoint must notice
        // the new budget before cell 257 and wake the other worker too.
        loop {
            let t = now().unwrap();
            if t >= until {
                break;
            }
            thread::sleep(until - t);
        }
        workers[0].1.send(()).unwrap();
        assert_eq!(workers[0].0.join(), Ok("expired"));
        let other = workers[1].0.0.borrow().signal.load(Ordering::Acquire);
        workers[1].1.send(()).unwrap();
        assert_eq!(other, EXPIRED);
        assert_eq!(workers[1].0.join(), Ok("expired"));
        assert!(
            workers
                .iter()
                .all(|(_, _, n)| n.load(Ordering::Relaxed) == 256)
        );
        assert_eq!(group.finish(false).unwrap_err(), DEADLINE_ERROR);
    }
}

#[test]
fn saturated_deadline_revision_cannot_validate_a_stale_snapshot() {
    let control = Control::default();
    let signal = Arc::new(AtomicU8::new(RUNNING));
    let mut watch = {
        let mut latch = control.lock().unwrap();
        latch.revision.store(usize::MAX - 1, Ordering::Relaxed);
        latch.shorten(now().unwrap() + Duration::from_secs(60));
        latch.register(&signal).unwrap()
    };
    let earlier = now().unwrap() + Duration::from_secs(30);
    control.lock().unwrap().shorten(earlier);
    watch.checkpoint(&control);
    assert_eq!(watch.seen, usize::MAX);
    assert_eq!(watch.deadline, Some(earlier));
}

#[test]
fn parent_unwind_cancels_observed_work_and_retains_the_next_delivery() {
    let mut group = Group::enter(true);
    let q = Slot::default();
    q.submit(&Buffer::new(1).unwrap());
    let (release, wait) = mpsc::channel();
    let w = start_map(&q, move |x| {
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(x)
    })
    .unwrap();
    assert_eq!(w.join_for(1), Ok("timeout"));
    let ticket = q.submit(&Buffer::new(1).unwrap());
    stop_unwinding();
    stop_unwinding();
    release.send(()).unwrap();
    assert!(!w.joined());
    assert_eq!(start_scan(&q).unwrap_err(), "task group is unwinding");
    assert_eq!(ticket.status(), "queued");
    assert_eq!(w.join(), Ok("cancelled"));
    assert!(w.0.borrow().observer.is_none());
    assert_eq!(group.finish(true), Ok(()));
    assert!(q.receive().is_ok());
}

#[test]
fn launching_failure_preserves_queue_ticket_and_contents() {
    let q = Slot::default();
    let b = Buffer::new(1).unwrap();
    b.acquire(true).unwrap().write(0, 31).unwrap();
    let t = q.submit(&b);
    let err = q.launch(|data| {
        assert_eq!(data, &[31]);
        Err("cannot start worker thread")
    });
    assert_eq!(err.unwrap_err(), "cannot start worker thread");
    assert_eq!(t.status(), "queued");
    assert_eq!(q.receive().unwrap().acquire(false).unwrap().read(0), Ok(31));
    assert_eq!(t.status(), "received");
}

#[test]
fn concurrent_start_receive_cancel_shutdown_have_one_claimant() {
    for _ in 0..48 {
        let q = Slot::default();
        let b = Buffer::new(1).unwrap();
        b.acquire(true).unwrap().write(0, 42).unwrap();
        let ticket = q.submit(&b);
        let start = Barrier::new(4);
        let (launched, got, cancelled) = thread::scope(|s| {
            let r = s.spawn(|| {
                start.wait();
                q.receive()
                    .ok()
                    .map(|b| b.acquire(false).unwrap().read(0).unwrap())
            });
            let c = s.spawn(|| {
                start.wait();
                ticket.cancel()
            });
            s.spawn(|| {
                start.wait();
                q.shutdown();
            });
            start.wait();
            let launched = q
                .launch(|data| Work::spawn(data, None, 1, prefix()))
                .ok()
                .map(|w| w.result().unwrap().acquire(false).unwrap().read(0).unwrap());
            (launched, r.join().unwrap(), c.join().unwrap())
        });
        let expected = match ticket.status() {
            "started" => (Some(42), None, false),
            "received" => (None, Some(42), false),
            "cancelled" => (None, None, true),
            "discarded" => (None, None, false),
            s => panic!("unexpected outcome {s}"),
        };
        assert_eq!((launched, got, cancelled), expected);
        assert!(!q.pending() && !ticket.cancel());
    }
}

#[test]
fn failed_completion_timestamp_does_not_consume_a_result_or_report_timeout() {
    let (send, mut observer) = Observer::channel();
    send.send((Err("clock failed"), Outcome::Completed(Some(vec![19]))))
        .unwrap();
    assert_eq!(
        observer.observe(now().unwrap()).unwrap_err(),
        "clock failed"
    );
    assert!(matches!(observer.wait(), Outcome::Completed(Some(v)) if v == [19]));
}

#[test]
fn failed_service_stops_drafts_and_preserves_the_first_cause_through_join() {
    let mut group = Group::enter(false);
    let q = Slot::default();
    q.submit(&Buffer::new(1).unwrap());
    let work = plan_map(&q, |_| panic!("draft ran")).unwrap();
    let control = current().unwrap();
    {
        let mut latch = control.lock().unwrap();
        latch.service_failed("clock unavailable");
        latch.service_failed("second failure");
        assert!(!latch.cancel());
    }
    assert_eq!(work.join(), Err("clock unavailable"));
    assert!(work.joined());
    assert!(
        group
            .finish(false)
            .unwrap_err()
            .contains("clock unavailable")
    );
}

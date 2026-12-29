use super::*;

fn planned(q: &Slot, f: impl Fn(i32) -> Result<i32, Failure> + Send + 'static) -> Work {
    q.submit(&Buffer::new(1).unwrap());
    plan_map(q, f).unwrap()
}

#[test]
fn all_three_worker_plans_match_an_independent_execution_order_oracle() {
    // None, one of three, or a distinct pair in either mode. A plan is
    // viable iff at least one permutation can execute it to completion.
    let mut rules = vec![None];
    for a in 0..3 {
        rules.push(Some(([a, a], false)));
        for b in a + 1..3 {
            for either in [true, false] {
                rules.push(Some(([a, b], either)));
            }
        }
    }
    let orders = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    for &a in &rules {
        for &b in &rules {
            for &c in &rules {
                let plan = [a, b, c];
                let viable = orders.iter().any(|rank| {
                    plan.iter().enumerate().all(|(i, rule)| {
                        rule.is_none_or(|([a, b], either)| {
                            if either {
                                rank[i] > rank[a].min(rank[b])
                            } else {
                                rank[i] > rank[a].max(rank[b])
                            }
                        })
                    })
                });
                for order in orders {
                    let mut waits = Waits::default();
                    for i in 0..3 {
                        waits.insert(i, false);
                    }
                    let accepted = order.into_iter().all(|i| {
                        plan[i].is_none_or(|(deps, either)| {
                            waits.register(i, deps, either, "1:1").is_ok()
                        })
                    });
                    assert_eq!(accepted, viable, "{plan:?}");
                }
            }
        }
    }
}

#[test]
fn rejected_rule_rolls_back_and_stopped_work_only_releases_on_commit() {
    let mut waits = Waits::default();
    for i in 1..=4 {
        waits.insert(i, false);
    }
    waits.register(1, [2, 3], true, "2:1").unwrap();
    waits.register(2, [1, 1], false, "3:1").unwrap();
    let err = waits.register(3, [1, 4], false, "4:1").unwrap_err();
    assert_eq!(
        err,
        "task dependency deadlock: #3 at 4:1 -> #1 at 2:1 -> #3"
    );
    waits.register(3, [4, 4], false, "5:1").unwrap();
    waits.stop(4);
    assert!(waits.release());
    assert!(!waits.ready(3));
    waits.commit(4);
    assert!(waits.ready(3) && !waits.ready(1));
    waits.commit(3);
    assert!(waits.ready(1) && !waits.ready(2));
    waits.commit(1);
    assert!(waits.ready(2));
}

#[test]
fn only_committed_predecessors_trigger_lane_reassessment() {
    let mut waits = Waits::default();
    for i in 1..=6 {
        waits.insert(i, true);
    }
    waits.register(3, [1, 2], false, "both").unwrap();
    waits.register(4, [2, 3], true, "either").unwrap();
    assert!(waits.register(1, [3, 5], false, "cycle").is_err());
    waits.stop(1);
    assert!(waits.release());
    assert!(!waits.commit(5)); // rejected dependency left no marker
    assert!(!waits.commit(6)); // independent
    assert!(waits.commit(2));
    assert!(!waits.ready(3) && waits.ready(4));
    assert!(!waits.commit(4));
    assert!(waits.commit(1)); // stopped predecessor still has a follower
    assert!(waits.ready(3));
    waits.commit(3);
    assert_eq!(waits.ready_large(), 0);
}

#[test]
fn either_does_not_wait_for_both_and_dependencies_do_not_join_or_take_results() {
    let mut group = Group::enter(false);
    let q = Slot::default();
    let (entered, observed) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let slow = planned(&q, move |_| {
        entered.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(1)
    });
    let independent = planned(&q, |_| Ok(2));
    let either = planned(&q, |_| Ok(3));
    let both = planned(&q, |_| Ok(4));
    after(&either, &slow, Some(&independent), true, "1:1").unwrap();
    after(&both, &slow, Some(&either), false, "2:1").unwrap();
    assert!(observed.try_recv().is_err());
    assert!(run_plan().unwrap());
    observed.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(either.join_for(1500), Ok("completed"));
    assert_eq!(both.join_for(10), Ok("timeout"));
    assert!(!independent.joined());
    release.send(()).unwrap();
    assert_eq!(both.join(), Ok("completed"));
    group.finish(false).unwrap();
    for (i, w) in [slow, independent, either, both].iter().enumerate() {
        assert!(w.joined());
        assert_eq!(
            w.result().unwrap().acquire(false).unwrap().read(0),
            Ok(i as i32 + 1)
        );
    }
}

#[test]
fn unlaunched_plan_deadline_wakes_without_any_parent_poll() {
    let mut group = Group::enter(false);
    let q = Slot::default();
    let w = planned(&q, |_| panic!("draft ran"));
    let ctrl = current().unwrap();
    // Observe publication directly: join_for would release the batch.
    ctrl.lock()
        .unwrap()
        .shorten(now().unwrap() + Duration::from_millis(20));
    {
        let mut job = w.0.borrow_mut();
        let observer = job.observer.as_mut().unwrap();
        observer.pending = Some(observer.done.recv_timeout(Duration::from_secs(2)).unwrap());
    }
    assert_eq!(w.join(), Ok("expired"));
    assert_eq!(group.finish(false).unwrap_err(), DEADLINE_ERROR);
}

#[test]
fn both_long_maps_must_yield_to_a_short_job_before_their_second_slice() {
    let mut group = Group::enter(false);
    let q = Slot::default();
    let mut long = Vec::new();
    // Without yielding, both lanes would wait for the parent inside their
    // second slice, and the short job queued behind them could not run.
    for _ in 0..BASE_LANES {
        q.submit(&Buffer::new((QUANTUM + 1) as i32).unwrap());
        let (release, wait) = mpsc::channel();
        let calls = AtomicUsize::new(0);
        let job = plan_map(&q, move |_| {
            let i = calls.fetch_add(1, Ordering::Relaxed);
            if i == QUANTUM {
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Ok(i as i32)
        })
        .unwrap();
        long.push((job, release));
    }
    let short = planned(&q, |_| Ok(42));
    let result = short.join_for(2000);
    for (_, release) in &long {
        let _ = release.send(());
    }
    assert_eq!(result, Ok("completed"));
    assert_eq!(
        short.result().unwrap().acquire(false).unwrap().read(0),
        Ok(42)
    );
    for (job, _) in long {
        let values = job.result().unwrap().acquire(false).unwrap();
        for i in 0..=QUANTUM as i32 {
            assert_eq!(values.read(i), Ok(i));
        }
    }
    group.finish(false).unwrap();
}

#[test]
fn full_reverse_chain_reuses_lanes_and_never_allocates_wait_threads() {
    let mut group = Group::enter(false);
    let q = Slot::default();
    let lanes = || {
        current()
            .unwrap()
            .lock()
            .unwrap()
            .lanes
            .iter()
            .map(|l| l.thread().id())
            .collect::<Vec<_>>()
    };
    let mut previous = None;
    for _ in 0..3 {
        let jobs: Vec<_> = (0..LIMIT).map(|_| planned(&q, |_| Ok(1))).collect();
        for pair in jobs.windows(2) {
            after(&pair[0], &pair[1], None, false, "1:1").unwrap();
        }
        let ids = lanes();
        assert_eq!(ids.len(), 2);
        assert_eq!(previous.get_or_insert(ids), &lanes());
        for job in jobs {
            assert_eq!(job.join_for(2000), Ok("completed"));
            let state = job.0.borrow();
            assert!(state.thread.is_none());
            assert!(state.observer.as_ref().unwrap().thread.is_none());
        }
    }
    group.finish(false).unwrap();
}

#[test]
fn large_jobs_scale_only_after_release_and_respect_the_group_budget() {
    for (limit, size, expected) in [
        (1, LARGE_JOB, 2),
        (4, LARGE_JOB - 1, 2),
        (3, LARGE_JOB, 3),
        (8, LARGE_JOB, 4),
    ] {
        let mut group = Group::enter(false);
        let control = current().unwrap();
        control.lock().unwrap().lane_limit = Some(limit);
        let q = Slot::default();
        for _ in 0..2 {
            let jobs: Vec<_> = (0..4)
                .map(|_| {
                    q.submit(&Buffer::open(vec![1; size]));
                    plan_scan(&q).unwrap()
                })
                .collect();
            assert_eq!(jobs[0].join_for(2000), Ok("completed"));
            assert_eq!(control.lock().unwrap().lanes.len(), expected);
            for job in jobs {
                let r = job.result().unwrap().acquire(false).unwrap();
                assert_eq!(r.read(size as i32 - 1), Ok(size as i32));
            }
        }
        group.finish(false).unwrap();
        assert!(control.lock().unwrap().lanes.is_empty());
    }
}

#[test]
fn dependency_fan_out_expands_on_commit_but_cancelled_jobs_do_not_count() {
    let mut group = Group::enter(false);
    let control = current().unwrap();
    control.lock().unwrap().lane_limit = Some(8);
    let q = Slot::default();
    let (release, wait) = mpsc::channel();
    let root = planned(&q, move |_| {
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(1)
    });
    let jobs: Vec<_> = (0..5)
        .map(|_| {
            q.submit(&Buffer::new(LARGE_JOB as i32).unwrap());
            let job = plan_scan(&q).unwrap();
            after(&job, &root, None, false, "edge").unwrap();
            job
        })
        .collect();
    assert!(jobs[0].request_stop());
    assert!(run_plan().unwrap());
    assert_eq!(control.lock().unwrap().lanes.len(), BASE_LANES);
    release.send(()).unwrap();
    assert_eq!(root.join_for(2000), Ok("completed"));
    assert_eq!(control.lock().unwrap().lanes.len(), 4);
    assert_eq!(jobs[0].join(), Ok("cancelled"));
    group.finish(false).unwrap();
}

#[test]
fn timeout_and_stop_do_not_return_the_read_permission_before_join() {
    let mut group = Group::enter(false);
    let q = Slot::default();
    let source = Buffer::open(vec![7; QUANTUM + 1]);
    let (release, wait) = mpsc::channel();
    let root = planned(&q, move |_| {
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(1)
    });
    let child = plan_read_scan(&source).unwrap();
    let alias = child.clone();
    after(&child, &root, None, false, "edge").unwrap();
    assert_eq!(child.join_for(1), Ok("timeout"));
    assert!(source.acquire(true).is_err());
    assert!(alias.request_stop());
    assert_eq!(q.submit(&source).status(), "borrowed");
    release.send(()).unwrap();
    assert_eq!(child.join_for(2000), Ok("cancelled"));
    assert_eq!(alias.result().unwrap_err(), "worker was cancelled");
    assert_eq!(q.submit(&source).status(), "queued");
    assert_eq!(q.receive().unwrap().acquire(false).unwrap().read(0), Ok(7));
    group.finish(false).unwrap();
}

#[test]
fn borrowed_inputs_survive_multiple_slices_and_all_group_exit_paths() {
    for exit in ["success", "overflow", "cancel", "expired", "unwind"] {
        let mut group = Group::enter(false);
        let mut data = vec![1; LARGE_JOB + 1];
        if exit == "overflow" {
            data[LARGE_JOB] = i32::MAX;
        }
        let source = Buffer::open(data);
        let work = plan_read_scan(&source).unwrap();
        assert!(!source.close());
        assert_eq!(source.state(), "closing");
        assert!(plan_read_scan(&source).is_err());
        match exit {
            "cancel" => assert!(cancel_group().unwrap()),
            "expired" => assert!(set_deadline(0).unwrap()),
            _ => {}
        }
        let result = group.finish(exit == "unwind");
        assert!(work.joined());
        assert_eq!(source.state(), "closed");
        match exit {
            "success" => {
                result.unwrap();
                let output = work.result().unwrap().acquire(false).unwrap();
                assert_eq!(output.read(LARGE_JOB as i32), Ok(LARGE_JOB as i32 + 1));
            }
            "overflow" => assert!(result.unwrap_err().contains("worker i32 overflow")),
            "cancel" => assert_eq!(result.unwrap_err(), CANCEL_ERROR),
            "expired" => assert_eq!(result.unwrap_err(), DEADLINE_ERROR),
            _ => result.unwrap(),
        }
        assert!(work.result().is_err());
    }
}

#[test]
fn last_range_reader_flushes_committed_writes_even_after_stop_or_failure() {
    for reason in ["cancel", "overflow", "success"] {
        let mut group = Group::enter(false);
        let b = Buffer::open(vec![2, i32::MAX, if reason == "overflow" { 1 } else { -7 }]);
        let (release, wait) = mpsc::channel();
        let q = Slot::default();
        let root = planned(&q, move |_| {
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(0)
        });
        let read = plan_range_scan(&b, 1, 3).unwrap();
        let write = plan_write_map(&b, 0, 1, |x| Ok(x * 4)).unwrap();
        after(&read, &root, None, false, "edge").unwrap();
        assert_eq!(write.join_for(2000), Ok("completed"));
        assert_eq!(read.join_for(1), Ok("timeout"));
        assert!(plan_range_scan(&b, 0, 1).is_err());
        assert_eq!(q.submit(&b).status(), "borrowed");
        if reason == "cancel" {
            assert!(read.request_stop());
            assert!(b.acquire(false).is_err());
        }
        release.send(()).unwrap();
        match reason {
            "cancel" => assert_eq!(read.join_for(2000), Ok("cancelled")),
            "overflow" => assert_eq!(read.join(), Err("worker i32 overflow")),
            _ => {
                let r = read.result().unwrap().acquire(false).unwrap();
                assert_eq!(r.read(1), Ok(i32::MAX - 7));
                assert!(r.read(2).is_err());
            }
        }
        assert_eq!(q.submit(&b).status(), "queued");
        let input = q.receive().unwrap().acquire(false).unwrap();
        assert_eq!(input.read(0), Ok(8));
        assert_eq!(input.read(1), Ok(i32::MAX));
        assert_eq!(group.finish(false).is_err(), reason == "overflow");
    }
}

#[test]
fn range_scan_can_finish_while_an_adjacent_writer_is_still_executing() {
    let mut group = Group::enter(false);
    let b = Buffer::open(vec![1; QUANTUM + 4]);
    let (go, gate) = mpsc::channel();
    let (signal, ready) = mpsc::channel();
    let w = plan_write_map(&b, 0, 1, move |_| {
        signal.send(()).unwrap();
        gate.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(9)
    })
    .unwrap();
    let r = plan_range_scan(&b, 1, QUANTUM as i32 + 4).unwrap();
    run_plan().unwrap();
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(r.join_for(2000), Ok("completed"));
    assert_eq!(
        r.result()
            .unwrap()
            .acquire(false)
            .unwrap()
            .read(QUANTUM as i32 + 2),
        Ok(QUANTUM as i32 + 3)
    );
    assert!(b.acquire(false).is_err());
    let next = plan_write_map(&b, 1, 2, |_| Ok(8)).unwrap();
    assert_eq!(next.join_for(2000), Ok("completed"));
    go.send(()).unwrap();
    assert_eq!(w.join(), Ok("completed"));
    let r = b.acquire(false).unwrap();
    assert_eq!((r.read(0), r.read(1)), (Ok(9), Ok(8)));
    group.finish(false).unwrap();
}

#[test]
fn hot_outputs_overwrite_each_cell_across_kernel_changes_and_tails() {
    use super::super::simd::{Map, Op};
    let mut group = Group::enter(false);
    for tail in [0, 1, 31, 32, 39, 255, 257] {
        let n = QUANTUM + tail;
        let hi = n as i32 + 1;
        let source = Buffer::open(vec![1; n + 2]);
        let seed = plan_range_scan(&source, 1, hi).unwrap().result().unwrap();
        let (lease, view) = seed.task_read().unwrap();
        let ptr = view.as_ptr();
        assert_eq!(view[n - 1], n as i32);
        drop((view, lease));
        assert!(seed.close());

        let map = Map::new(|x| Scalar::Add.apply(x, 2), Some(Op::Add(2)));
        plan_write_map(&source, 1, hi, map).unwrap().join().unwrap();
        let (lease, view) = source.task_read().unwrap();
        assert_eq!((view[0], view[n + 1]), (1, 1));
        assert!(view[1..=n].iter().all(|&x| x == 3));
        drop((view, lease));

        let result = plan_range_scan(&source, 1, hi).unwrap().result().unwrap();
        let (lease, view) = result.task_read().unwrap();
        assert_eq!(view.as_ptr(), ptr);
        assert_eq!(view.len(), n);
        for (i, &value) in view.iter().enumerate() {
            assert_eq!(value, 3 * (i + 1) as i32);
        }
        drop((view, lease));
        assert!(result.close());
    }
    group.finish(false).unwrap();
}

#[test]
fn reused_outputs_never_publish_old_cells_on_stop_or_failure() {
    let mut group = Group::enter(false);
    let n = QUANTUM + 1;
    let b = Buffer::open(vec![1; n]);
    let end = n as i32;
    for reason in ["cancel", "fail"] {
        let scan = plan_read_scan(&b).unwrap().result().unwrap();
        assert_eq!(scan.acquire(false).unwrap().read(end - 1), Ok(end));
        assert!(scan.close());
        let calls = AtomicUsize::new(0);
        let w = plan_write_map(&b, 0, end, move |_| {
            if calls.fetch_add(1, Ordering::Relaxed) == QUANTUM {
                Err("last cell failed")
            } else {
                Ok(99)
            }
        })
        .unwrap();
        if reason == "cancel" {
            assert!(w.request_stop());
            assert_eq!(w.join(), Ok("cancelled"));
        } else {
            assert_eq!(w.join(), Err("last cell failed"));
        }
        let r = b.acquire(false).unwrap();
        for i in 0..end {
            assert_eq!(r.read(i), Ok(1));
        }
    }
    assert!(
        group
            .finish(false)
            .unwrap_err()
            .contains("last cell failed")
    );
}

#[test]
fn adjacent_writers_can_execute_concurrently_on_the_same_input() {
    let mut group = Group::enter(false);
    let b = Buffer::open(vec![3, 7]);
    let (send_left, left) = mpsc::channel();
    let (send_right, right) = mpsc::channel();
    // Each invocation must begin before the other can finish. A serial
    // implementation or a lock across the kernel would time out here.
    plan_write_map(&b, 0, 1, move |x| {
        send_left.send(x).unwrap();
        right
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "right stalled")
    })
    .unwrap();
    plan_write_map(&b, 1, 2, move |x| {
        send_right.send(x).unwrap();
        left.recv_timeout(Duration::from_secs(5))
            .map_err(|_| "left stalled")
    })
    .unwrap();
    group.finish(false).unwrap();
    let r = b.acquire(false).unwrap();
    assert_eq!((r.read(0), r.read(1)), (Ok(7), Ok(3)));
}

#[test]
fn timed_out_writer_keeps_exclusivity_and_cancellation_discards_every_slice() {
    let mut group = Group::enter(false);
    let b = Buffer::open(vec![5; QUANTUM + 2]);
    // Seed the second writer's exact size with nonzero, initialized prefixes.
    let seed = plan_range_scan(&b, 1, QUANTUM as i32 + 2)
        .unwrap()
        .result()
        .unwrap();
    assert!(seed.close());
    let (signal, ready) = mpsc::channel();
    let (resume, gate) = mpsc::channel();
    let counter = AtomicUsize::new(0);
    let first = plan_write_map(&b, 0, 1, |x| Ok(x + 7)).unwrap();
    let second = plan_write_map(&b, 1, QUANTUM as i32 + 2, move |_| {
        if counter.fetch_add(1, Ordering::Relaxed) == QUANTUM {
            signal.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        Ok(99)
    })
    .unwrap();
    assert!(run_plan().unwrap());
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(first.join_for(2000), Ok("completed"));
    assert_eq!(second.join_for(0), Ok("timeout"));
    assert!(second.request_stop());
    assert!(plan_write_map(&b, 0, 1, Ok).is_err());
    assert!(plan_write_map(&b, 1, 2, Ok).is_err());
    assert!(b.acquire(false).is_err());
    resume.send(()).unwrap();
    assert_eq!(second.join(), Ok("cancelled"));
    let moved = b.transfer().unwrap();
    let lease = moved.acquire(false).unwrap();
    assert_eq!(lease.read(0), Ok(12));
    for i in 1..=QUANTUM + 1 {
        assert_eq!(lease.read(i as i32), Ok(5));
    }
    group.finish(false).unwrap();
}

#[test]
fn write_permissions_survive_nested_groups_and_return_once_on_every_exit() {
    for reason in ["panic", "cancel", "expire", "unwind", "normal"] {
        let mut outer = Group::enter(false);
        let b = Buffer::open(vec![1, 2, 3]);
        let a = plan_write_map(&b, 0, 1, |_| Ok(11)).unwrap();
        let mut inner = Group::enter(false);
        assert!(plan_write_map(&b, 0, 2, Ok).is_err());
        let w = plan_write_map(&b, 1, 3, move |x| {
            if x == 3 && reason == "panic" {
                panic!("last cell");
            }
            Ok(x + 10)
        })
        .unwrap();
        match reason {
            "cancel" => assert!(cancel_group().unwrap()),
            "expire" => assert!(set_deadline(0).unwrap()),
            _ => {}
        }
        let outcome = inner.finish(reason == "unwind");
        assert_eq!(outcome.is_ok(), matches!(reason, "normal" | "unwind"));
        assert!(w.joined());
        assert!(b.acquire(false).is_err());
        assert_eq!(a.join(), Ok("completed"));
        let lease = b.acquire(true).unwrap();
        assert_eq!(lease.read(0), Ok(11));
        assert_eq!(lease.read(1), Ok(if reason == "normal" { 12 } else { 2 }));
        assert_eq!(lease.read(2), Ok(if reason == "normal" { 13 } else { 3 }));
        lease.write(0, 88).unwrap();
        assert_eq!(a.join_for(0), Ok("completed"));
        assert_eq!(lease.read(0), Ok(88));
        outer.finish(false).unwrap();
    }
}

#[test]
fn closing_waits_for_empty_and_nonempty_write_ranges() {
    let mut group = Group::enter(false);
    let b = Buffer::new(3).unwrap();
    let w = plan_write_map(&b, 0, 3, |_| Ok(1)).unwrap();
    let empty = plan_write_map(&b, 2, 2, |_| panic!("empty range")).unwrap();
    assert!(!b.close());
    assert_eq!(w.join(), Ok("completed"));
    assert_eq!(b.state(), "closing");
    assert_eq!(
        plan_write_map(&b, 3, 3, Ok).unwrap_err(),
        "buffer is closing"
    );
    assert_eq!(empty.join(), Ok("completed"));
    assert_eq!(b.state(), "closed");
    group.finish(false).unwrap();
}

#[test]
fn stopping_at_yield_discards_partial_data_and_releases_dependents() {
    let mut group = Group::enter(false);
    let q = Slot::default();
    let (at_boundary, ready) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    q.submit(&Buffer::new((QUANTUM + 1) as i32).unwrap());
    let a = plan_map(&q, move |_| {
        if calls.fetch_add(1, Ordering::Relaxed) + 1 == QUANTUM {
            at_boundary.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        Ok(42)
    })
    .unwrap();
    let b = planned(&q, |_| Ok(3));
    after(&b, &a, None, false, "1:1").unwrap();
    assert!(run_plan().unwrap());
    ready.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(a.request_stop());
    assert_eq!(b.join_for(0), Ok("timeout"));
    assert!(!a.joined());
    resume.send(()).unwrap();
    assert_eq!(b.join_for(2000), Ok("completed"));
    assert_eq!(a.join(), Ok("cancelled"));
    assert_eq!(count.load(Ordering::Relaxed), QUANTUM);
    assert_eq!(a.result().unwrap_err(), "worker was cancelled");
    group.finish(false).unwrap();
}

#[test]
fn failed_frame_cleanup_still_commits_and_unblocks_the_next_job() {
    struct Fault;
    impl Drop for Fault {
        fn drop(&mut self) {
            std::panic::resume_unwind(Box::new("cleanup"));
        }
    }
    let mut group = Group::enter(false);
    let q = Slot::default();
    let fault = Fault;
    let a = planned(&q, move |_| {
        let _keep = &fault;
        Ok(1)
    });
    let b = planned(&q, |_| Ok(2));
    after(&b, &a, None, false, "1:1").unwrap();
    assert_eq!(b.join_for(2000), Ok("completed"));
    assert_eq!(a.join(), Err("worker panicked"));
    assert_eq!(
        group.finish(false).unwrap_err(),
        "parallel all: #1: worker panicked"
    );
}

#[test]
fn fast_failure_and_panics_stop_planned_dependents_before_they_can_run() {
    let mut group = Group::enter(true);
    let q = Slot::default();
    let a = planned(&q, |_| Ok(1));
    let b = planned(&q, |_| std::panic::resume_unwind(Box::new("test")));
    after(&a, &b, None, false, "1:1").unwrap();
    assert_eq!(a.join_for(2000), Ok("cancelled"));
    assert_eq!(a.result().unwrap_err(), "worker panicked");
    assert_eq!(
        group.finish(false).unwrap_err(),
        "parallel: #2: worker panicked"
    );
    assert!(b.joined());
}

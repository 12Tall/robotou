use super::Buffer;
use std::rc::Rc;

#[test]
fn transfer_moves_the_allocation_and_never_links_generations() {
    let old = Buffer::new(1024).unwrap();
    let ptr = old.0.borrow().data.cells().as_ptr();
    old.acquire(true).unwrap().write(1023, 42).unwrap();
    let mut current = old.clone();
    for _ in 0..1024 {
        let prev = current;
        current = prev.transfer().unwrap();
        assert_ne!(current, prev);
        assert_eq!(current.0.borrow().data.cells().as_ptr(), ptr);
        assert_eq!(prev.0.borrow().data.cells().capacity(), 0);
        assert_eq!(prev.state(), "transferred");
        assert!(!prev.close() && !prev.try_close());
        assert_eq!(prev.try_transfer(), prev);
        assert_eq!(prev.transfer().unwrap_err(), "buffer ownership transferred");
    }
    assert_eq!(current.acquire(false).unwrap().read(1023), Ok(42));
    let weak = Rc::downgrade(&current.0);
    drop(current);
    assert!(weak.upgrade().is_none());
    assert_eq!(old.state(), "transferred");
}

#[test]
fn task_readers_share_the_original_allocation_and_never_trigger_copy_on_write() {
    let source = Buffer::open(vec![4, 5, 6]);
    let ptr = source.0.borrow().data.cells().as_ptr();
    let local = source.acquire(false).unwrap();
    let (a, first) = source.task_read().unwrap();
    let (b, second) = source.task_read().unwrap();
    assert_eq!(first.as_ptr(), ptr);
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    assert_eq!(local.read(1), Ok(5));
    drop((a, b, local, first));
    // Simulate a late worker view even after all logical permissions were
    // returned. A new writer or transfer still cannot detach those cells.
    assert!(source.acquire(true).is_err());
    assert!(source.transfer().is_err());
    drop(second);
    source.acquire(true).unwrap().write(1, 7).unwrap();
    let next = source.transfer().unwrap();
    assert_eq!(next.0.borrow().data.cells().as_ptr(), ptr);
    assert_eq!(next.acquire(false).unwrap().read(1), Ok(7));
}

#[test]
fn write_intervals_match_cell_occupancy_and_preserve_the_original_allocation() {
    let b = Buffer::open(vec![1; 10]);
    let ptr = b.0.borrow().data.cells().as_ptr();
    for (lo, hi) in [(-1, 0), (3, 2), (10, 11), (0, i32::MAX), (i32::MIN, 0)] {
        assert_eq!(
            b.task_write(lo, hi).unwrap_err(),
            "buffer write range out of bounds"
        );
    }
    let right = b.task_write(7, 9).unwrap();
    let left = b.task_write(1, 4).unwrap();
    assert_eq!(right.input().0.as_ptr(), ptr);
    assert!(std::sync::Arc::ptr_eq(&left.input().0, &right.input().0));
    left.complete(vec![2; 3], Default::default());
    for lo in 0..=10 {
        for hi in lo..=10 {
            let free = (lo..hi).all(|i| ![1, 2, 3, 7, 8].contains(&i));
            assert_eq!(b.clone().task_write(lo, hi).is_ok(), free, "{lo}..{hi}");
        }
    }
    assert!(b.task_read().is_err());
    assert!(b.acquire(true).is_err());
    assert!(!b.try_close());
    assert!(b.transfer().is_err());
    drop(right);
    let next = b.transfer().unwrap();
    assert_eq!(next.0.borrow().data.cells().as_ptr(), ptr);
    assert_eq!(
        next.0.borrow().data.cells(),
        &[1, 2, 2, 2, 1, 1, 1, 1, 1, 1]
    );
}

#[test]
fn mixed_range_admission_matches_each_cell_in_both_orders() {
    let b = Buffer::new(6).unwrap();
    for first_writes in [false, true] {
        for lo in 0..=6 {
            for hi in lo..=6 {
                let first = b.task_range(lo, hi, first_writes).unwrap();
                for second_writes in [false, true] {
                    for a in 0..=6 {
                        for z in a..=6 {
                            let overlap = (lo..hi).any(|i| (a..z).contains(&i));
                            let allowed = !(overlap && (first_writes || second_writes));
                            assert_eq!(
                                b.clone().task_range(a, z, second_writes).is_ok(),
                                allowed,
                                "{lo}..{hi} write={first_writes}, {a}..{z} write={second_writes}"
                            );
                        }
                    }
                }
                assert!(!b.try_close());
                assert!(b.transfer().is_err());
                assert!(b.acquire(true).is_err());
                drop(first);
                b.acquire(true).unwrap();
            }
        }
    }
}

#[test]
fn whole_readers_and_duplicated_ranges_release_independently() {
    let b = Buffer::open(vec![10, 20, 30]);
    let local = b.acquire(false).unwrap();
    let a = b.task_range(1, 3, false).unwrap();
    let other = b.task_range(1, 3, false).unwrap();
    let (whole, view) = b.task_read().unwrap();
    assert!(std::sync::Arc::ptr_eq(&view, &a.input().0));
    drop((a, local));
    assert!(b.task_write(0, 1).is_err());
    drop((view, whole));
    assert!(b.task_write(1, 2).is_err());
    b.task_write(0, 1)
        .unwrap()
        .complete(vec![99], Default::default());
    assert!(b.task_range(0, 1, false).is_err());
    assert!(b.acquire(false).is_err());
    drop(other);
    assert_eq!(b.acquire(false).unwrap().read(0), Ok(99));
    let last = b.task_range(0, 2, false).unwrap();
    let (whole, view) = b.task_read().unwrap();
    assert!(!b.close());
    drop(last);
    assert_eq!(view[0], 99);
    assert_eq!(b.state(), "closing");
    drop((view, whole));
    assert_eq!(b.state(), "closed");
}

#[test]
fn scratch_reuses_only_full_outputs_and_is_bounded_by_capacity_and_count() {
    use super::{MAX_ELEMENTS, Scratch};
    let cache = Scratch::default();
    let n = Scratch::MIN;
    cache.recycle(vec![1; n - 1]);
    let mut partial = Vec::with_capacity(n);
    partial.resize(n - 1, 23);
    cache.recycle(partial);
    assert!(cache.0.borrow().is_empty());
    let cells = vec![17; n];
    let ptr = cells.as_ptr();
    cache.recycle(cells);
    let miss = cache.take_output(n + 1).unwrap();
    assert_ne!(miss.as_ptr(), ptr);
    assert!(miss.is_empty());
    let hit = cache.take_output(n).unwrap();
    assert_eq!(hit.as_ptr(), ptr);
    assert_eq!(hit, vec![17; n]);
    assert!(cache.0.borrow().is_empty());
    for _ in 0..2 * Scratch::SLOTS {
        cache.recycle(vec![2; n]);
    }
    assert_eq!(cache.0.borrow().len(), Scratch::SLOTS);
    cache.recycle(vec![0; MAX_ELEMENTS as usize]);
    assert_eq!(cache.0.borrow().len(), 1);
    assert_eq!(cache.0.borrow()[0].capacity(), MAX_ELEMENTS as usize);
}

#[test]
fn scratch_only_receives_confirmed_patches_and_fully_closed_results() {
    let cache = super::Scratch::default();
    let n = super::Scratch::MIN;
    let b = Buffer::open(vec![0; n + 1]);
    let reader = b.task_range(n as i32, n as i32 + 1, false).unwrap();
    let cells = vec![42; n];
    let original = cells.as_ptr();
    b.task_write(0, n as i32)
        .unwrap()
        .complete(cells, cache.link());
    assert!(cache.0.borrow().is_empty());
    drop(reader);
    assert_eq!(b.acquire(false).unwrap().read(0), Ok(42));
    let mut recycled = cache.take_output(n).unwrap();
    assert_eq!(recycled.as_ptr(), original);
    assert_eq!(recycled, vec![42; n]);
    recycled.fill(7);
    let result = Buffer::result(recycled, cache.link());
    let alias = result.clone();
    let (read, view) = result.task_read().unwrap();
    assert!(!alias.close());
    assert!(cache.0.borrow().is_empty());
    assert_eq!(view[0], 7);
    drop(view);
    drop(read);
    assert!(result.close());
    assert_eq!(cache.0.borrow().len(), 1);
    let reused = cache.take_output(n).unwrap();
    assert_eq!(reused.as_ptr(), original);
    assert_eq!(reused, vec![7; n]);
    assert!(cache.0.borrow().is_empty());
}

#[test]
fn transferred_or_still_shared_storage_never_reenters_scratch() {
    let cache = super::Scratch::default();
    let n = super::Scratch::MIN;
    let result = Buffer::result(vec![11; n], cache.link());
    let moved = result.transfer().unwrap();
    assert!(!result.close());
    assert_eq!(moved.acquire(false).unwrap().read(1), Ok(11));
    assert!(moved.close());
    let another = Buffer::result(vec![22; n], cache.link());
    let (read, view) = another.task_read().unwrap();
    drop(read);
    assert!(another.close());
    assert_eq!(view[0], 22);
    assert!(cache.0.borrow().is_empty());
    let late = Buffer::result(vec![33; n], cache.link());
    let weak = cache.link();
    drop(cache);
    assert!(weak.0.upgrade().is_none());
    assert_eq!(late.acquire(false).unwrap().read(2), Ok(33));
    assert!(late.close());
}

#[test]
fn failed_handoffs_neither_displace_leases_nor_start_closing() {
    for write in [false, true] {
        let b = Buffer::new(1).unwrap();
        let lease = b.acquire(write).unwrap();
        assert_eq!(
            b.transfer().unwrap_err(),
            "cannot transfer a borrowed buffer"
        );
        assert_eq!(b.try_transfer(), b);
        assert_eq!(b.state(), "open");
        assert_eq!(lease.read(0), Ok(0));
        assert!(!b.close());
        assert_eq!(b.transfer().unwrap_err(), "buffer is closing");
        assert_eq!(b.try_transfer(), b);
        assert!(lease.release());
        assert_eq!(b.transfer().unwrap_err(), "buffer is closed");
        assert_eq!(b.try_transfer(), b);
        assert!(b.close());
    }
}

#[test]
fn old_permit_cannot_release_a_successor_writer() {
    let b = Buffer::new(0).unwrap();
    let stale = b.acquire(true).unwrap();
    assert!(stale.release());
    let next = b.try_transfer();
    assert_ne!(next, b);
    let writer = next.acquire(true).unwrap();
    assert!(!stale.release());
    assert!(b.acquire(false).is_err());
    assert!(!next.try_close());
    assert!(writer.release());
    assert!(next.close());
    assert!(!b.close());
}

#[test]
fn aliases_revoke_a_single_permit_not_the_next_writer() {
    let b = Buffer::new(1).unwrap();
    let first = b.acquire(true).unwrap();
    let copy = first.clone();
    drop(first);
    assert!(!b.try_close());
    assert!(copy.release());
    let next = b.acquire(true).unwrap();
    assert!(!copy.release());
    drop(copy);
    assert!(b.acquire(false).is_err());
    assert!(!b.close());
    assert_eq!(next.write(0, 42), Ok(42));
    assert_eq!(next.read(0), Ok(42));
    drop(next);
    assert_eq!(b.state(), "closed");
    assert!(b.close() && b.try_close());
}

#[test]
fn read_admissions_only_finish_pending_close_on_final_drop() {
    let b = Buffer::new(0).unwrap();
    let a = b.acquire(false).unwrap();
    assert!(!b.try_close());
    let second = b.acquire(false).unwrap();
    assert!(!b.close());
    assert!(!b.try_close());
    drop(a);
    assert_eq!(b.state(), "closing");
    assert!(b.acquire(false).is_err());
    let copy = second.clone();
    drop(second);
    assert_eq!(b.state(), "closing");
    drop(copy);
    assert_eq!(b.state(), "closed");
    assert!(b.acquire(true).is_err());
}

#[test]
fn lease_keeps_storage_alive_without_a_buffer_binding() {
    let w = Buffer::new(1).unwrap().acquire(true).unwrap();
    assert_eq!(w.read(0), Ok(0));
    assert_eq!(w.write(0, i32::MIN), Ok(i32::MIN));
    assert_eq!(w.read(0), Ok(i32::MIN));
    assert!(w.release());
    assert!(w.read(0).is_err());
}

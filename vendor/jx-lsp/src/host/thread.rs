//! Rust closures need a real TLS block and destructor processing. Keep the
//! pthread ABI for that boundary. JX owns the guarded stack and the join.
use super::super::{
    memory::{PAGE, Region},
    syscall,
};
use std::ffi::c_void;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const STACK_BYTES: usize = 2 * 1024 * 1024;

// Linux x86-64 glibc and musl use an opaque 56-byte, 8-aligned pthread_attr_t.
#[repr(C)]
struct Attr([u64; 7]);

unsafe extern "C" {
    fn pthread_attr_init(attr: *mut Attr) -> i32;
    fn pthread_attr_destroy(attr: *mut Attr) -> i32;
    fn pthread_attr_setstack(attr: *mut Attr, base: *mut c_void, size: usize) -> i32;
    fn pthread_create(
        id: *mut usize,
        attr: *const Attr,
        entry: extern "C" fn(*mut c_void) -> *mut c_void,
        arg: *mut c_void,
    ) -> i32;
    fn pthread_join(id: usize, result: *mut *mut c_void) -> i32;
}

fn check(status: i32) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status))
    }
}

#[derive(Debug)]
pub(crate) struct JoinHandle<T> {
    id: usize,
    stack: Option<Region>,
    finished: Arc<AtomicBool>,
    result: std::marker::PhantomData<T>,
    #[cfg(test)]
    thread: Arc<std::sync::OnceLock<std::thread::Thread>>,
}

impl<T> JoinHandle<T> {
    #[cfg(test)]
    pub(crate) fn thread(&self) -> &std::thread::Thread {
        self.thread.wait()
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    fn collect(&mut self) -> std::thread::Result<T> {
        let mut result = std::ptr::null_mut();
        // SAFETY: this is the only owner of a joinable thread, never itself.
        // Never free a stack or hand back a loan if the join cannot be proven.
        if unsafe { pthread_join(self.id, &mut result) } != 0 || result.is_null() {
            std::process::abort();
        }
        self.stack.take();
        // SAFETY: entry returns exactly one boxed Result<T> after running F.
        unsafe { *Box::from_raw(result.cast::<std::thread::Result<T>>()) }
    }

    pub(crate) fn join(mut self) -> std::thread::Result<T> {
        self.collect()
    }
}

impl<T> Drop for JoinHandle<T> {
    fn drop(&mut self) {
        if self.stack.is_some() {
            let _ = self.collect();
        }
    }
}

struct Start<F> {
    run: F,
    name: [u8; 16],
    finished: Arc<AtomicBool>,
    #[cfg(test)]
    thread: Arc<std::sync::OnceLock<std::thread::Thread>>,
}

extern "C" fn entry<T, F: FnOnce() -> T>(arg: *mut c_void) -> *mut c_void {
    // SAFETY: successful pthread_create transferred the matching box once.
    let start = unsafe { *Box::from_raw(arg.cast::<Start<F>>()) };
    // SAFETY: PR_SET_NAME reads a terminated 16-byte buffer.
    unsafe {
        let _ = syscall(157, [15, start.name.as_ptr() as usize, 0, 0, 0, 0]);
    }
    #[cfg(test)]
    let _ = start.thread.set(std::thread::current());
    let result = catch_unwind(AssertUnwindSafe(start.run));
    start.finished.store(true, Ordering::Release);
    Box::into_raw(Box::new(result)).cast()
}

pub(crate) fn spawn<T: Send + 'static, F: FnOnce() -> T + Send + 'static>(
    name: &str,
    run: F,
) -> io::Result<JoinHandle<T>> {
    let mut stack = Region::new(STACK_BYTES + PAGE)?;
    let base = stack.bytes_mut().as_mut_ptr();
    // SAFETY: protect the low page of this private downward-growing stack.
    // Do not form slices over the region again. Drop only unmaps it.
    unsafe { syscall(10, [base as usize, PAGE, 0, 0, 0, 0]) }?;
    let mut handle = JoinHandle {
        id: 0,
        stack: None,
        finished: Arc::new(AtomicBool::new(false)),
        result: std::marker::PhantomData,
        #[cfg(test)]
        thread: Arc::default(),
    };
    let mut start = Box::new(Start {
        run,
        name: [0; 16],
        finished: handle.finished.clone(),
        #[cfg(test)]
        thread: handle.thread.clone(),
    });
    let n = name.len().min(15);
    start.name[..n].copy_from_slice(&name.as_bytes()[..n]);
    let mut attr = Attr([0; 7]);
    // SAFETY: initialized attributes are destroyed once on either path.
    // The mapping outlives the thread and pthread_join, including TLS teardown.
    unsafe {
        check(pthread_attr_init(&mut attr))?;
        let result = check(pthread_attr_setstack(
            &mut attr,
            base.add(PAGE).cast(),
            STACK_BYTES,
        ))
        .and_then(|()| {
            let arg = Box::into_raw(start);
            let created = pthread_create(&mut handle.id, &attr, entry::<T, F>, arg.cast());
            if created != 0 {
                drop(Box::from_raw(arg));
            }
            check(created)
        });
        pthread_attr_destroy(&mut attr);
        result?;
    }
    handle.stack = Some(stack);
    Ok(handle)
}

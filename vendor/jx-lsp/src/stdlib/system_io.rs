// Rust reference implementation for Linux LP64 targets.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
pub fn clock(id: i32) -> Option<(i64, i64)> {
    unsafe extern "C" {
        fn clock_gettime(id: i32, result: *mut i64) -> i32;
    }
    let mut ts = [0i64; 2];
    // SAFETY: on Linux LP64 a timespec contains two signed 64-bit words.
    let status = unsafe { clock_gettime(id, ts.as_mut_ptr()) };
    (status == 0 && (0..1_000_000_000).contains(&ts[1])).then_some((ts[0], ts[1]))
}

#[cfg(target_os = "linux")]
pub fn random(bytes: &mut [u8]) -> std::io::Result<usize> {
    unsafe extern "C" {
        fn getrandom(buf: *mut u8, len: usize, flags: u32) -> isize;
    }
    // SAFETY: the writable slice lives through this synchronous call.
    usize::try_from(unsafe { getrandom(bytes.as_mut_ptr(), bytes.len(), 0) })
        .map_err(|_| std::io::Error::last_os_error())
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
pub fn clock(_: i32) -> Option<(i64, i64)> {
    None
}

#[cfg(not(target_os = "linux"))]
pub fn random(_: &mut [u8]) -> std::io::Result<usize> {
    Err(std::io::ErrorKind::Unsupported.into())
}

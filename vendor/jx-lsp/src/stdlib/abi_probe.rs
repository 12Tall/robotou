// Shared with the optional Rust AOT emitter. No JX layout crosses the ABI.
unsafe extern "C" {
    fn jx_probe_mix(left: i32, base: i64, right: i32) -> i64;
    fn jx_probe_sum(bytes: *const u8, available: usize, length: i32, out: *mut i64) -> i32;
}

pub fn mix(left: i32, base: i64, right: i32) -> i64 {
    // SAFETY: the fixed probe.h signature takes only signed scalars.
    unsafe { jx_probe_mix(left, base, right) }
}

pub fn byte_sum(text: &str, length: i32) -> i64 {
    let mut result = 0;
    let bytes = if text.is_empty() {
        std::ptr::null()
    } else {
        text.as_ptr()
    };
    // SAFETY: the caller owns both regions until return. The fixture checks
    // length against the actual byte count before reading, and retains nothing.
    let status = unsafe { jx_probe_sum(bytes, text.len(), length, &mut result) };
    if status == 0 {
        result
    } else {
        i64::from(status)
    }
}

// The integer ABI preserves signed zeros and lets generated programs call
// the same routine without requiring a floating-point calling convention.
pub(crate) fn eval(op: u32, x: f64, y: f64) -> f64 {
    unsafe extern "C" {
        fn jx_elementary_eval(op: u32, x: u64, y: u64) -> u64;
    }
    // SAFETY: the linked leaf routine accepts bit patterns, uses only its
    // own stack and read-only constants, and returns one binary64 payload.
    f64::from_bits(unsafe { jx_elementary_eval(op, x.to_bits(), y.to_bits()) })
}

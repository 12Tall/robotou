// Shared by VM and strict AOT. Dispatch once per checkpoint block, never
// across one. A failing block is private to the task and is never published.
#[cfg(test)]
#[path = "simd_tests.rs"]
mod tests;

type Result32 = Result<(), &'static str>;
const OVERFLOW: &str = "worker i32 overflow";

pub trait Block: Send + 'static {
    // None means an owned, in-place input. Borrowed inputs are disjoint
    // from the output and are sliced to exactly the same length. With Some,
    // dst may be recycled: read only src and overwrite all of dst on success.
    fn run(&mut self, dst: &mut [i32], src: Option<&[i32]>) -> Result32;
}

impl<F> Block for F
where
    F: FnMut(i32) -> Result<i32, &'static str> + Send + 'static,
{
    fn run(&mut self, dst: &mut [i32], src: Option<&[i32]>) -> Result32 {
        if let Some(input) = src {
            assert_eq!(dst.len(), input.len());
            for (cell, &x) in dst.iter_mut().zip(input) {
                *cell = self(x)?;
            }
        } else {
            for cell in dst {
                *cell = self(*cell)?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Op {
    Add(i32),
    Sub(i32),
    MulAdd(i32, i32),
    Square,
    Abs,
    Clamp(i32, i32),
    And(i32),
    Or(i32),
    Xor(i32),
}

#[derive(Clone, Copy)]
pub struct Map<F> {
    scalar: F,
    op: Option<Op>,
}

impl<F> Map<F> {
    pub fn new(scalar: F, op: Option<Op>) -> Self {
        Self { scalar, op }
    }
}

impl<F: Block> Block for Map<F> {
    fn run(&mut self, dst: &mut [i32], src: Option<&[i32]>) -> Result32 {
        let n = match self.op {
            Some(op) => vectors(dst, src, Some(op), &mut 0)?,
            None => 0,
        };
        self.scalar.run(&mut dst[n..], src.map(|s| &s[n..]))
    }
}

pub struct Prefix(i32);

pub fn prefix() -> Prefix {
    Prefix(0)
}

impl Block for Prefix {
    fn run(&mut self, dst: &mut [i32], src: Option<&[i32]>) -> Result32 {
        let n = vectors(dst, src, None, &mut self.0)?;
        for i in n..dst.len() {
            let x = src.map_or_else(|| dst[i], |s| s[i]);
            self.0 = self.0.checked_add(x).ok_or(OVERFLOW)?;
            dst[i] = self.0;
        }
        Ok(())
    }
}

fn vectors(
    dst: &mut [i32],
    src: Option<&[i32]>,
    op: Option<Op>,
    carry: &mut i32,
) -> Result<usize, &'static str> {
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (op, carry);
    debug_assert!(src.is_none_or(|s| s.len() == dst.len()));
    #[cfg(target_arch = "x86_64")]
    if dst.len() >= 32 && std::is_x86_feature_detected!("avx2") {
        let (blocks, _) = dst.as_chunks_mut::<8>();
        let input = src.map(|s| s.as_chunks::<8>().0);
        // SAFETY: CPUID and OS support were checked above. Each load/store
        // in avx2 uses a complete eight-element array, including at the tail.
        unsafe {
            avx2(blocks, input, op, carry)?;
        }
        return Ok(blocks.len() * 8);
    }
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avx2(
    dst: &mut [[i32; 8]],
    src: Option<&[[i32; 8]]>,
    op: Option<Op>,
    carry: &mut i32,
) -> Result32 {
    use std::arch::x86_64::*;
    let mut base = _mm256_set1_epi32(*carry);
    let mut errors = _mm256_setzero_si256();
    // Keep operation dispatch outside the hot loop. Each expansion sees
    // exactly one operation and can be unrolled independently by LLVM.
    macro_rules! blocks {
        ($x:ident => $body:expr) => {
            for (i, out) in dst.iter_mut().enumerate() {
                let input = src.map_or(&*out, |s| &s[i]);
                // SAFETY: input is a live [i32; 8]; no alignment is required.
                let $x = unsafe { _mm256_loadu_si256(input.as_ptr().cast()) };
                let y = $body;
                // SAFETY: out is an exclusive [i32; 8]. Even for in-place
                // execution, the input borrow ended at the load above.
                unsafe {
                    _mm256_storeu_si256(out.as_mut_ptr().cast(), y);
                }
            }
        };
    }
    match op {
        None => blocks!(x => {
            // Prefixes modulo 2^32 in each 128-bit half. Add the low
            // half's total to the high half, then the preceding block.
            let pairs = _mm256_add_epi32(x, _mm256_slli_si256::<4>(x));
            let halves = _mm256_add_epi32(pairs, _mm256_slli_si256::<8>(pairs));
            let ends = _mm256_shuffle_epi32::<0xff>(halves);
            let offset = _mm256_permute2x128_si256::<0x08>(ends, ends);
            let local = _mm256_add_epi32(halves, offset);
            let sums = _mm256_add_epi32(local, base);
            // Only the add depends on the previous block, not the shuffle.
            let delta = _mm256_permutevar8x32_epi32(local, _mm256_set1_epi32(7));
            base = _mm256_add_epi32(base, delta);
            // Check the original sequential additions, NOT the temporary
            // tree sums. The first overflowing lane has a valid previous
            // prefix, recovered exactly by wrapping subtraction.
            let prev = _mm256_sub_epi32(sums, x);
            let bad = _mm256_and_si256(_mm256_xor_si256(prev, sums), _mm256_xor_si256(x, sums));
            errors = _mm256_or_si256(errors, bad);
            sums
        }),
        Some(Op::Add(k)) | Some(Op::Sub(k)) => blocks!(x => {
            let rhs = _mm256_set1_epi32(k);
            let (y, sign) = if matches!(op, Some(Op::Add(_))) {
                let y = _mm256_add_epi32(x, rhs);
                (y, _mm256_xor_si256(rhs, y))
            } else {
                (_mm256_sub_epi32(x, rhs), _mm256_xor_si256(x, rhs))
            };
            errors = _mm256_or_si256(errors, _mm256_and_si256(_mm256_xor_si256(x, y), sign));
            y
        }),
        Some(Op::Abs) => blocks!(x => {
            // The only negative absolute value is abs(i32::MIN).
            let y = _mm256_abs_epi32(x);
            errors = _mm256_or_si256(errors, y);
            y
        }),
        Some(Op::Clamp(lo, hi)) => blocks!(x => {
            _mm256_min_epi32(_mm256_max_epi32(x, _mm256_set1_epi32(lo)), _mm256_set1_epi32(hi))
        }),
        Some(Op::Square) => blocks!(x => {
            // floor(sqrt(i32::MAX)) = 46340. Signed comparisons also catch MIN.
            let high = _mm256_cmpgt_epi32(x, _mm256_set1_epi32(46340));
            let low = _mm256_cmpgt_epi32(_mm256_set1_epi32(-46340), x);
            errors = _mm256_or_si256(errors, _mm256_or_si256(high, low));
            _mm256_mullo_epi32(x, x)
        }),
        Some(Op::MulAdd(k, bias)) => blocks!(x => {
            let rhs = _mm256_set1_epi32(k);
            // Widen even and odd products separately. A signed product
            // fits when its high word is the low word's sign extension.
            let even = _mm256_mul_epi32(x, rhs);
            let odd = _mm256_mul_epi32(_mm256_srli_epi64::<32>(x), rhs);
            let lo = _mm256_blend_epi32::<0xaa>(even, _mm256_slli_epi64::<32>(odd));
            let hi = _mm256_blend_epi32::<0xaa>(_mm256_srli_epi64::<32>(even), odd);
            let fits = _mm256_cmpeq_epi32(hi, _mm256_srai_epi32::<31>(lo));
            errors = _mm256_or_si256(errors, _mm256_xor_si256(fits, _mm256_set1_epi32(-1)));
            // The multiplication and addition are checked separately, even
            // when the final mathematical result would fit after cancellation.
            if bias == 0 {
                lo
            } else {
                let add = _mm256_set1_epi32(bias);
                let y = _mm256_add_epi32(lo, add);
                let bad = _mm256_and_si256(_mm256_xor_si256(lo, y), _mm256_xor_si256(add, y));
                errors = _mm256_or_si256(errors, bad);
                y
            }
        }),
        Some(Op::And(k)) => blocks!(x => _mm256_and_si256(x, _mm256_set1_epi32(k))),
        Some(Op::Or(k)) => blocks!(x => _mm256_or_si256(x, _mm256_set1_epi32(k))),
        Some(Op::Xor(k)) => blocks!(x => _mm256_xor_si256(x, _mm256_set1_epi32(k))),
    }
    if _mm256_movemask_ps(_mm256_castsi256_ps(errors)) != 0 {
        return Err(OVERFLOW);
    }
    *carry = _mm256_extract_epi32::<0>(base);
    Ok(())
}

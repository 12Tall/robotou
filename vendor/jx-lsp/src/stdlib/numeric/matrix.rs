//! Dense row-major matrices. The scalar and SIMD reductions visit k in the
//! same order. Parallel lanes represent different output columns.
extern crate alloc;
use self::alloc::{vec, vec::Vec};
pub(super) const MAX_ELEMENTS: usize = 1 << 20;
const MAX_PRODUCTS: usize = 1 << 27;

type Result<T> = core::result::Result<T, &'static str>;

fn area(rows: usize, cols: usize) -> Result<usize> {
    rows.checked_mul(cols)
        .filter(|&n| n <= MAX_ELEMENTS)
        .ok_or("matrix size exceeds 1048576 elements")
}

pub(super) fn multiply(
    a: &[f64],
    b: &[f64],
    rows: usize,
    inner: usize,
    cols: usize,
) -> Result<Vec<f64>> {
    if rows == 0 || inner == 0 || cols == 0 {
        return Err("matrix dimensions must be positive");
    }
    let left = area(rows, inner)?;
    let right = area(inner, cols)?;
    let size = area(rows, cols)?;
    if size > MAX_PRODUCTS / inner {
        return Err("matrix multiplication work limit exceeded");
    }
    if a.len() != left || b.len() != right {
        return Err("matrix dimensions do not match array lengths");
    }
    let mut out = vec![0.0; size];
    #[cfg(target_arch = "x86_64")]
    if rows >= 4 && cols >= 8 && inner >= 8 && super::avx2() {
        // SAFETY: feature detection above, exact buffer sizes checked above.
        unsafe { tiled(a, b, &mut out, inner, cols) };
        return Ok(out);
    }
    scalar(a, b, &mut out, inner, cols);
    Ok(out)
}

pub(super) fn scalar(a: &[f64], b: &[f64], out: &mut [f64], inner: usize, cols: usize) {
    for (left, row) in a.chunks_exact(inner).zip(out.chunks_exact_mut(cols)) {
        for (&x, right) in left.iter().zip(b.chunks_exact(cols)) {
            for (cell, &y) in row.iter_mut().zip(right) {
                *cell += x * y;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn tiled(a: &[f64], b: &[f64], out: &mut [f64], inner: usize, cols: usize) {
    use core::arch::x86_64::*;
    let rows = out.len() / cols / 4 * 4;
    for i in (0..rows).step_by(4) {
        for j in (0..cols).step_by(8) {
            // A short final tile overlaps its predecessor. It writes fresh
            // dot products, so recomputing those lanes never double-counts.
            let j = j.min(cols - 8);
            let mut acc = [[_mm256_setzero_pd(); 2]; 4];
            // SAFETY: each block covers four complete rows, eight complete
            // columns. k stays in the common dimension. No alignment assumed.
            unsafe {
                for k in 0..inner {
                    let right = b.as_ptr().add(k * cols + j);
                    let lo = _mm256_loadu_pd(right);
                    let hi = _mm256_loadu_pd(right.add(4));
                    for (r, pair) in acc.iter_mut().enumerate() {
                        let x = _mm256_set1_pd(*a.get_unchecked((i + r) * inner + k));
                        pair[0] = _mm256_add_pd(pair[0], _mm256_mul_pd(x, lo));
                        pair[1] = _mm256_add_pd(pair[1], _mm256_mul_pd(x, hi));
                    }
                }
                for (r, pair) in acc.iter().enumerate() {
                    let dst = out.as_mut_ptr().add((i + r) * cols + j);
                    _mm256_storeu_pd(dst, pair[0]);
                    _mm256_storeu_pd(dst.add(4), pair[1]);
                }
            }
        }
    }
    scalar(&a[rows * inner..], b, &mut out[rows * cols..], inner, cols);
}

// Partial pivoting. Both arrays are private snapshots owned by this call.
pub(super) fn solve(mut a: Vec<f64>, mut b: Vec<f64>) -> Result<Vec<f64>> {
    let n = b.len();
    if !(1..=512).contains(&n) || a.len() != n * n {
        return Err("expected an n by n matrix and 1..512 right-hand values");
    }
    for col in 0..n {
        let pivot = (col..n)
            .max_by(|&i, &j| a[i * n + col].abs().total_cmp(&a[j * n + col].abs()))
            .unwrap();
        if a[pivot * n + col] == 0.0 {
            return Err("singular matrix");
        }
        if col != pivot {
            for j in col..n {
                a.swap(pivot * n + j, col * n + j);
            }
            b.swap(pivot, col);
        }
        for i in col + 1..n {
            let factor = a[i * n + col] / a[col * n + col];
            for j in col + 1..n {
                a[i * n + j] -= factor * a[col * n + j];
                if !a[i * n + j].is_finite() {
                    return Err("non-finite matrix elimination");
                }
            }
            b[i] -= factor * b[col];
        }
    }
    for i in (0..n).rev() {
        for j in i + 1..n {
            b[i] -= a[i * n + j] * b[j];
        }
        b[i] /= a[i * n + i];
    }
    Ok(b)
}

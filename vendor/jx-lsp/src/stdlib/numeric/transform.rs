//! Complex Fourier transforms. Power-of-two sizes use iterative radix two.
//! Other lengths use a direct sum or a zero-padded chirp convolution.
extern crate alloc;
use self::alloc::{vec, vec::Vec};
use core::f64::consts::TAU;

// The VM and generated programs must round every root alike, so neither may
// use the host math library. Callers reduce the phase to [-pi, pi].
#[cfg(target_arch = "x86_64")]
fn sin_cos(x: f64) -> (f64, f64) {
    let mut sc = [0.0; 2];
    // SAFETY: reads one f64, writes two, and leaves the x87 stack empty.
    unsafe {
        core::arch::asm!(
            "fld qword ptr [{x}]",
            "fsincos",
            "fstp qword ptr [{out} + 8]",
            "fstp qword ptr [{out}]",
            x = in(reg) &x,
            out = in(reg) sc.as_mut_ptr(),
            out("st(0)") _, out("st(1)") _, out("st(2)") _, out("st(3)") _,
            out("st(4)") _, out("st(5)") _, out("st(6)") _, out("st(7)") _,
            options(nostack),
        );
    }
    (sc[0], sc[1])
}
#[cfg(not(target_arch = "x86_64"))]
fn sin_cos(x: f64) -> (f64, f64) {
    x.sin_cos()
}

#[derive(Clone, Copy, Default)]
struct Complex {
    re: f64,
    im: f64,
}

impl Complex {
    fn conj(self) -> Self {
        Self {
            re: self.re,
            im: -self.im,
        }
    }

    fn mul(self, rhs: Self) -> Self {
        Self {
            re: self.re * rhs.re - self.im * rhs.im,
            im: self.re * rhs.im + self.im * rhs.re,
        }
    }

    // Reduce the integer phase before converting to f64. Return exact
    // quadrantal roots to avoid injecting noise into constant spectra.
    fn root(index: usize, period: usize) -> Self {
        let k = index % period;
        let (re, im) = if k == 0 {
            (1.0, 0.0)
        } else if 4 * k == period {
            (0.0, -1.0)
        } else if 2 * k == period {
            (-1.0, 0.0)
        } else if 4 * k == 3 * period {
            (0.0, 1.0)
        } else {
            let angle = if k <= period / 2 {
                -(k as f64)
            } else {
                (period - k) as f64
            };
            let (sin, cos) = sin_cos(TAU * angle / period as f64);
            (cos, sin)
        };
        Self { re, im }
    }
}

fn roots(n: usize) -> Vec<Complex> {
    (0..n / 2).map(|k| Complex::root(k, n)).collect()
}

fn radix(data: &mut [Complex], roots: &[Complex], inverse: bool) {
    let n = data.len();
    if n == 1 {
        return;
    }
    let shift = usize::BITS - n.ilog2();
    for i in 0..n {
        let j = i.reverse_bits() >> shift;
        if j > i {
            data.swap(i, j);
        }
    }
    let mut width = 2;
    while width <= n {
        let step = n / width;
        for block in data.chunks_exact_mut(width) {
            let (evens, odds) = block.split_at_mut(width / 2);
            for (j, (even, odd)) in evens.iter_mut().zip(odds).enumerate() {
                let w = roots[j * step];
                let product = odd.mul(if inverse { w.conj() } else { w });
                *odd = Complex {
                    re: even.re - product.re,
                    im: even.im - product.im,
                };
                even.re += product.re;
                even.im += product.im;
            }
        }
        width *= 2;
    }
    if inverse {
        for z in data {
            z.re /= n as f64;
            z.im /= n as f64;
        }
    }
}

fn bluestein(data: &mut [Complex]) {
    let n = data.len();
    let size = (2 * n - 1).next_power_of_two();
    let roots = roots(size);
    let mut a = vec![Complex::default(); size];
    let mut b = vec![Complex::default(); size];
    // 2jk = j² + k² - (j-k)². Mirror the negative lags into the
    // high half of the circular convolution and leave the gap zero.
    let chirp: Vec<_> = (0..n).map(|i| Complex::root(i * i, 2 * n)).collect();
    for i in 0..n {
        a[i] = data[i].mul(chirp[i]);
        b[i] = chirp[i].conj();
        if i != 0 {
            b[size - i] = b[i];
        }
    }
    radix(&mut a, &roots, false);
    radix(&mut b, &roots, false);
    for (x, y) in a.iter_mut().zip(b) {
        *x = x.mul(y);
    }
    radix(&mut a, &roots, true);
    for i in 0..n {
        data[i] = a[i].mul(chirp[i]);
    }
}

// At short lengths the cost of three padded transforms can exceed a
// direct DFT. A table avoids transcendental calls inside the inner loop.
fn direct(real: &[f64], imag: &[f64], inverse: bool) -> (Vec<f64>, Vec<f64>) {
    let n = real.len();
    let weights: Vec<_> = (0..n)
        .map(|i| {
            let w = Complex::root(i, n);
            if inverse { w.conj() } else { w }
        })
        .collect();
    let scale = if inverse { 1.0 / n as f64 } else { 1.0 };
    (0..n)
        .map(|k| {
            let mut z = Complex::default();
            let mut phase = 0;
            for (&re, &im) in real.iter().zip(imag) {
                let term = weights[phase].mul(Complex { re, im });
                z.re += term.re;
                z.im += term.im;
                phase += k;
                if phase >= n {
                    phase -= n;
                }
            }
            (z.re * scale, z.im * scale)
        })
        .unzip()
}

pub(super) fn transform(
    real: &[f64],
    imag: &[f64],
    inverse: bool,
) -> Result<(Vec<f64>, Vec<f64>), &'static str> {
    let n = real.len();
    if n != imag.len() || !(1..=65536).contains(&n) {
        return Err("expected equal real and imaginary lengths in 1..65536");
    }
    if !n.is_power_of_two() && n * n <= 20 * (2 * n - 1).next_power_of_two() {
        return Ok(direct(real, imag, inverse));
    }
    let mut data: Vec<_> = real
        .iter()
        .zip(imag)
        .map(|(&re, &im)| Complex { re, im })
        .collect();
    if n.is_power_of_two() {
        radix(&mut data, &roots(n), inverse);
    } else {
        if inverse {
            for z in &mut data {
                *z = z.conj();
            }
        }
        bluestein(&mut data);
        if inverse {
            for z in &mut data {
                z.re /= n as f64;
                z.im /= -(n as f64);
            }
        }
    }
    Ok(data.into_iter().map(|z| (z.re, z.im)).unzip())
}

//! Real-valued reductions and sampled data. The caller checks finite inputs.
type Result<T> = core::result::Result<T, &'static str>;

// Neumaier summation keeps the residual even when a new term is larger
// than the running sum. Products are rounded to binary64 before reduction.
pub(super) fn sum(values: impl Iterator<Item = f64>) -> f64 {
    let (mut s, mut error) = (0.0_f64, 0.0);
    for x in values {
        let next = s + x;
        error += if s.abs() >= x.abs() {
            (s - next) + x
        } else {
            (x - next) + s
        };
        s = next;
    }
    s + error
}

pub(super) fn dot(x: &[f64], y: &[f64]) -> Result<f64> {
    if x.len() != y.len() {
        return Err("expected equal array lengths");
    }
    Ok(sum(x.iter().zip(y).map(|(a, b)| a * b)))
}

pub(super) fn mean(x: &[f64]) -> Result<f64> {
    if x.is_empty() {
        return Err("expected a nonempty sample");
    }
    let total = sum(x.iter().copied());
    if total.is_finite() {
        return Ok(total / x.len() as f64);
    }
    // The mean of finite numbers is bounded even when their sum overflows.
    let scale = x.iter().map(|v| v.abs()).fold(0.0, f64::max);
    Ok((sum(x.iter().map(|v| v / scale)) / x.len() as f64) * scale)
}

pub(super) fn dispersion(x: &[f64], ddof: usize, deviation: bool) -> Result<f64> {
    if ddof >= x.len() {
        return Err("expected 0 <= ddof < sample length");
    }
    let center = mean(x)?;
    let mut scale = x.iter().map(|v| (v - center).abs()).fold(0.0, f64::max);
    if scale == 0.0 {
        return Ok(0.0);
    }
    let wide = !scale.is_finite();
    if wide {
        scale = x.iter().map(|v| v.abs()).fold(0.0, f64::max);
    }
    // Rescale before squaring. Correct the residual of a rounded mean,
    // e.g. the midpoint of adjacent large representable integers.
    let deviations = x.iter().map(|v| {
        if wide {
            v / scale - center / scale
        } else {
            (v - center) / scale
        }
    });
    let residual = sum(deviations.clone());
    let squares = sum(deviations.map(|d| d * d));
    let normalized =
        (squares - residual * residual / x.len() as f64).max(0.0) / (x.len() - ddof) as f64;
    Ok(if deviation {
        scale * super::sqrt(normalized)
    } else {
        scale * (scale * normalized)
    })
}

fn grid(x: &[f64], y: &[f64]) -> Result<()> {
    if x.len() < 2 || x.len() != y.len() || x.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err("expected equal lengths >= 2 and strictly increasing x");
    }
    Ok(())
}

pub(super) fn trapezoid(x: &[f64], y: &[f64]) -> Result<f64> {
    grid(x, y)?;
    Ok(sum(x.windows(2).zip(y.windows(2)).map(|(xs, ys)| {
        let width = xs[1] - xs[0];
        let height = ys[0] + ys[1];
        if !width.is_finite() {
            (xs[1] * 0.5 - xs[0] * 0.5) * height
        } else if !height.is_finite() {
            width * (ys[0] * 0.5 + ys[1] * 0.5)
        } else if width >= 1.0 {
            (0.5 * width) * height
        } else {
            width * (0.5 * height)
        }
    })))
}

pub(super) fn interpolate(x: &[f64], y: &[f64], point: f64) -> Result<f64> {
    grid(x, y)?;
    let i = x.partition_point(|&v| v < point);
    if x.get(i) == Some(&point) {
        return Ok(y[i]);
    }
    if i == 0 || i == x.len() {
        return Err("interpolation point outside the grid");
    }
    let width = x[i] - x[i - 1];
    let t = if width.is_finite() {
        (point - x[i - 1]) / width
    } else {
        (point * 0.5 - x[i - 1] * 0.5) / (x[i] * 0.5 - x[i - 1] * 0.5)
    };
    let (a, b) = (y[i - 1], y[i]);
    Ok(if a.is_sign_positive() == b.is_sign_positive() {
        a + t * (b - a)
    } else {
        (1.0 - t) * a + t * b
    })
}

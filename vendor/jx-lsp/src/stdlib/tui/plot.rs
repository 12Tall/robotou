use super::alloc::{string::String, vec, vec::Vec};
use super::{Result, Value, elementary::Op, number, rounded};

fn sin_cos(x: f64) -> (f64, f64) {
    (Op::Sin.apply(x, 0.), Op::Cos.apply(x, 0.))
}

fn radius(p: &[f64]) -> f64 {
    // Already centered and scaled to [-2, 2] in each dimension.
    let squared = p[0] * p[0] + p[1] * p[1] + p[2] * p[2];
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use core::arch::x86_64::*;
        _mm_cvtsd_f64(_mm_sqrt_sd(_mm_setzero_pd(), _mm_set_sd(squared)))
    }
    #[cfg(not(target_arch = "x86_64"))]
    squared.sqrt()
}

type Point = (usize, usize);
struct Canvas(Vec<Vec<u8>>);
impl Canvas {
    fn new((w, h): Point) -> Self {
        Self(vec![vec![b' '; w]; h])
    }
    fn put(&mut self, (x, y): Point, c: u8) {
        self.0[y][x] = c
    }
    fn line(&mut self, (x, y): Point, (u, v): Point, c: u8) {
        let n = x.abs_diff(u).max(y.abs_diff(v)).max(1);
        let at = |a: usize, b: usize, i: usize| (a * (n - i) + b * i + n / 2) / n;
        for i in 0..=n {
            self.put((at(x, u, i), at(y, v, i)), c)
        }
    }
    fn render(self) -> String {
        self.0
            .into_iter()
            .map(|s| String::from_utf8(s).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn values(v: &Value, limit: usize) -> Result<Vec<f64>> {
    let a = v.array_elements().ok_or("expected flat numeric array")?;
    if a.is_empty() || a.len() > limit {
        return Err("empty or oversized data");
    }
    a.iter().map(number).collect()
}

pub(super) fn chart(data: &Value, mode: &str, size: Point) -> Result<String> {
    let bars = match mode {
        "line" => false,
        "bar" => true,
        _ => return Err("expected line or bar"),
    };
    let (w, h) = size;
    let mut data = values(data, 4096)?;
    // Normalize before subtracting extrema so [-MAX, MAX] stays finite.
    let scale = data.iter().map(|x| x.abs()).fold(0., f64::max);
    if scale > 0. {
        for v in &mut data {
            *v /= scale
        }
    }
    let initial = if bars { 0. } else { data[0] };
    let lo = data.iter().copied().fold(initial, f64::min);
    let hi = data.iter().copied().fold(initial, f64::max);
    let row = |x: f64| {
        if hi == lo {
            h / 2
        } else {
            rounded(((hi - x) / (hi - lo)).clamp(0., 1.) * (h - 1) as f64)
        }
    };
    let mut canvas = Canvas::new(size);
    let zero = row(0.);
    if lo <= 0. && hi >= 0. {
        canvas.line((0, zero), (w - 1, zero), b'-')
    }
    let n = data.len();
    let mut prev = None;
    for (i, v) in data.into_iter().enumerate() {
        let y = row(v);
        if bars {
            let start = i * w / n;
            let end = ((i + 1) * w / n)
                .saturating_sub(usize::from(w >= 2 * n))
                .max(start + 1);
            if v != 0. {
                for x in start..end {
                    canvas.line((x, zero), (x, y), b'#')
                }
            }
        } else {
            let x = if n == 1 {
                w / 2
            } else {
                (i * (w - 1) + (n - 1) / 2) / (n - 1)
            };
            if let Some(p) = prev {
                canvas.line(p, (x, y), b'*')
            }
            canvas.put((x, y), b'*');
            prev = Some((x, y));
        }
    }
    Ok(canvas.render())
}

// Scale to a unit sphere about the bounding box center. A camera at z=3
// keeps all points in front of the near plane at every rotation.
pub(super) fn wireframe(
    vertices: &Value,
    edges: &Value,
    yaw: f64,
    pitch: f64,
    size: Point,
) -> Result<String> {
    let mut xyz = values(vertices, 3 * 1024)?;
    let pairs = edges.array_elements().ok_or("expected edge indices")?;
    if xyz.len() % 3 != 0 || pairs.is_empty() || pairs.len() % 2 != 0 || pairs.len() > 8192 {
        return Err("expected xyz triples and 1..4096 index pairs");
    }
    let scale = xyz.iter().map(|v| v.abs()).fold(0., f64::max);
    let mut low = [1.0f64; 3];
    let mut high = [-1.0f64; 3];
    for (i, x) in xyz.iter_mut().enumerate() {
        if scale > 0. {
            *x /= scale
        }
        low[i % 3] = low[i % 3].min(*x);
        high[i % 3] = high[i % 3].max(*x);
    }
    for (i, x) in xyz.iter_mut().enumerate() {
        *x -= (low[i % 3] + high[i % 3]) * 0.5;
    }
    let radius = xyz
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| radius(p))
        .fold(0., f64::max);
    if radius == 0. {
        return Err("model has no extent");
    }
    let (sy, cy) = sin_cos(yaw);
    let (sp, cp) = sin_cos(pitch);
    let (w, h) = size;
    let span = ((w - 1) as f64 * 0.5).min((h - 1) as f64);
    let project = |v: f64, n: usize| rounded(((n - 1) as f64 * 0.5 + v).clamp(0., (n - 1) as f64));
    let points: Vec<_> = xyz
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| {
            let (x, y, z) = (p[0] / radius, p[1] / radius, p[2] / radius);
            let (x, z) = (cy * x + sy * z, cy * z - sy * x);
            let (y, z) = (cp * y - sp * z, cp * z + sp * y);
            let k = span * 1.4 / (3. - z);
            ((project(2. * k * x, w), project(-k * y, h)), z)
        })
        .collect();
    let get = |i: &Value| match i {
        Value::Int(i) => points
            .get(*i as usize)
            .copied()
            .ok_or("edge index outside model"),
        _ => Err("expected i32 edge indices"),
    };
    let mut segments = Vec::with_capacity(pairs.len() / 2);
    for edge in pairs.as_chunks::<2>().0 {
        let (a, z) = get(&edge[0])?;
        let (b, t) = get(&edge[1])?;
        segments.push((z + t, a, b));
    }
    segments.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let mut canvas = Canvas::new(size);
    for (depth, a, b) in segments {
        let ch = if depth < -0.4 {
            b'.'
        } else if depth > 0.4 {
            b'#'
        } else {
            b'+'
        };
        canvas.line(a, b, ch);
    }
    for (point, _) in points {
        canvas.put(point, b'o')
    }
    Ok(canvas.render())
}

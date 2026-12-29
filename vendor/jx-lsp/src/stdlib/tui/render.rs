//! Pure widgets. All runtimes supply borrowed strings and flat array views.
extern crate alloc;
use self::alloc::{string::String, vec::Vec};
use super::elementary;
#[path = "layout.rs"]
pub(crate) mod layout;
#[path = "plot.rs"]
mod plot;

pub type Result<T> = core::result::Result<T, &'static str>;
include!("limits.rs");

macro_rules! registry {
    (widgets { $($op:ident => $name:literal ($($arg:ident),*) -> $result:ident),+ $(,)? } screen $screen:tt) => {
        #[derive(Clone, Copy)]
        pub enum Op { $($op),+ }
        pub const OPS: &[(Op, &str, usize)] = &[$((Op::$op, $name, [$(stringify!($arg)),*].len())),+];
    };
}
include!("registry.rs");

pub enum Value<'a> {
    Int(i32),
    Bool(bool),
    Number(f64),
    Text(&'a str),
    Array(Vec<Self>),
    Invalid,
}

impl Value<'_> {
    pub fn array(len: usize, get: impl FnMut(usize) -> Self) -> Self {
        // One extra item suffices to reject arrays larger than the largest
        // accepted input (4096 pairs). Never descend into nested containers.
        Self::Array((0..len.min(8193)).map(get).collect())
    }

    fn array_elements(&self) -> Option<&[Self]> {
        if let Self::Array(items) = self {
            Some(items)
        } else {
            None
        }
    }
}

// These coordinates and bar lengths are bounded by MAX_COLS. Avoid a
// libm round call, including the half-way case immediately below 0.5.
fn rounded(x: f64) -> usize {
    let n = x as usize;
    n + usize::from(x - n as f64 >= 0.5)
}

fn number(v: &Value) -> Result<f64> {
    match v {
        Value::Int(n) => Ok(f64::from(*n)),
        Value::Number(n) if n.is_finite() => Ok(*n),
        _ => Err("expected finite i32 or f64"),
    }
}
fn text<'a>(v: &Value<'a>) -> Result<&'a str> {
    match v {
        Value::Text(t) if t.len() <= MAX_TEXT => Ok(t),
        _ => Err("expected text up to 128 KiB"),
    }
}
fn length(n: i32, min: usize, max: usize) -> Result<usize> {
    let n = n as usize;
    if (min..=max).contains(&n) {
        Ok(n)
    } else {
        Err("invalid size or index")
    }
}
fn dims(w: i32, h: i32) -> Result<(usize, usize)> {
    Ok((length(w, 2, MAX_COLS)?, length(h, 2, MAX_ROWS)?))
}

impl Op {
    pub fn run(self, args: &[Value]) -> Result<String> {
        use Value::{Bool, Int};
        let result = match (self, args) {
            (Self::Panel, [title, body, Int(w), Int(h), Bool(focus)]) => layout::panel(
                text(title)?,
                text(body)?,
                length(*w, 4, MAX_COLS)?,
                length(*h, 3, MAX_ROWS)?,
                *focus,
            ),
            (Self::Beside, [a, b, Int(gap)]) => {
                layout::beside(text(a)?, text(b)?, length(*gap, 0, MAX_COLS)?)?
            }
            (Self::Menu, [items, Int(index), Int(width)]) => {
                let items = items.array_elements().ok_or("expected menu items")?;
                length(items.len() as i32, 1, MAX_ROWS)?;
                let selected = length(*index, 0, items.len() - 1)?;
                layout::menu(items, selected, length(*width, 3, MAX_COLS)?)?
            }
            (Self::Gauge, [v, Int(width)]) => {
                layout::gauge(number(v)?, length(*width, 8, MAX_COLS)?)?
            }
            (Self::Chart, [data, mode, Int(w), Int(h)]) => {
                plot::chart(data, text(mode)?, dims(*w, *h)?)?
            }
            (Self::Wire, [points, edges, yaw, pitch, Int(w), Int(h)]) => {
                plot::wireframe(points, edges, number(yaw)?, number(pitch)?, dims(*w, *h)?)?
            }
            _ => return Err("invalid arguments"),
        };
        Ok(result)
    }
}

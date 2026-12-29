//! Terminal-independent widgets plus a single interactive screen per VM thread.
mod event;
mod frame;
mod render;
use super::elementary;
use render::{MAX_COLS, MAX_ROWS, MAX_TEXT, Result, layout};
mod screen;
pub(crate) use screen::close;

use super::Builtin;
use crate::lexer::{Pos, Result as VmResult};
use crate::value::{Type, Value};

macro_rules! registry {
    (widgets { $($widget:tt)* } screen { $($screen:tt)* }) => {
        all_ops! { $($widget)* $($screen)* }
    };
}
macro_rules! all_ops {
    ($($op:ident => $name:literal ($($arg:ident),*) -> $result:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Op { $($op),+ }
        pub(super) const EXPORTS: &[Builtin] = &[$(Builtin::Tui(Op::$op)),+];
        impl Op {
            pub(crate) fn name(self) -> &'static str {
                match self {$(Self::$op => $name),+}
            }
            pub(super) fn signature(self) -> (&'static [Type], Type) {
                match self {$(Self::$op => (&[$(Type::$arg),*], Type::$result)),+}
            }
        }
    };
}

include!("tui/registry.rs");

impl Op {
    pub(crate) fn interactive(self) -> bool {
        self as usize >= render::OPS.len()
    }
}

fn scalar(value: &Value) -> render::Value<'_> {
    match value {
        Value::Int(n) => render::Value::Int(*n),
        Value::Bool(b) => render::Value::Bool(*b),
        Value::Number(n) => render::Value::Number(*n),
        Value::Text(s) => render::Value::Text(s),
        _ => render::Value::Invalid,
    }
}
fn text(v: &Value) -> Result<&str> {
    match v {
        Value::Text(t) if t.len() <= MAX_TEXT => Ok(t),
        _ => Err("expected text up to 128 KiB"),
    }
}
impl Op {
    pub(super) fn call(self, args: &[Value], pos: Pos) -> VmResult<Value> {
        self.run(args)
            .map_err(|e| pos.error(format!("{}: {e}", self.name())))
    }

    fn run(self, args: &[Value]) -> Result<Value> {
        use Value::{Bool, Int};
        if let Some(&(op, _, _)) = render::OPS.get(self as usize) {
            let arrays: Vec<_> = args.iter().map(Value::array_elements).collect();
            let values: Vec<_> = args
                .iter()
                .zip(&arrays)
                .map(|(arg, items)| match items {
                    Some(a) => render::Value::array(a.len(), |i| scalar(&a[i])),
                    None => scalar(arg),
                })
                .collect();
            return op.run(&values).map(|s| Value::Text(s.into()));
        }
        match (self, args) {
            (Self::Info, []) => Ok(screen::info()),
            (Self::Open, [Bool(mouse)]) => screen::open(*mouse).map(Bool),
            (Self::Draw, [body]) => screen::draw(text(body)?, &[]).map(Int),
            (Self::Styled, [body, palette]) => {
                let entries = palette.array_elements().ok_or("expected row colors")?;
                if entries.len() > MAX_ROWS {
                    return Err("too many row colors");
                }
                let colors = entries
                    .iter()
                    .map(|v| match v {
                        Int(n @ 0..=16) => Ok(*n as u8),
                        _ => Err("expected row color in 0..16"),
                    })
                    .collect::<Result<Vec<_>>>()?;
                screen::draw(text(body)?, &colors).map(Int)
            }
            (Self::Read, [Int(ms)]) if (0..=60000).contains(ms) => screen::read(*ms),
            (Self::Read, [Int(_)]) => Err("timeout must be 0..60000 ms"),
            (Self::Close, []) => Ok(Bool(close())),
            _ => Err("invalid arguments"),
        }
    }
}

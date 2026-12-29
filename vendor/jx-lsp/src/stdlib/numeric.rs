//! VM numerical routines consume finite scalar arrays. Nothing borrows VM
//! storage while a kernel runs or publishes partially computed results.
mod matrix;
mod statistics;
mod transform;

use super::Builtin;
use crate::lexer::{Pos, Result as VmResult};
use crate::value::{ArrayConstraintUndo, Type, Value};

type Result<T> = std::result::Result<T, &'static str>;

macro_rules! registry {
    ($($op:ident => $name:literal ($($arg:ident),*) -> $result:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Op { $($op),+ }
        pub(super) const EXPORTS: &[Builtin] = &[$(Builtin::Numeric(Op::$op)),+];
        impl Op {
            pub(super) fn name(self) -> &'static str {
                match self {$(Self::$op => $name),+}
            }
            pub(super) fn signature(self) -> (&'static [Type], Type) {
                match self {$(Self::$op => (&[$(Type::$arg),*], Type::$result)),+}
            }
        }
    };
}

include!("numeric/registry.rs");
include!("numeric/run.rs");

#[cfg(target_arch = "x86_64")]
fn avx2() -> bool {
    is_x86_feature_detected!("avx2")
}
fn sqrt(x: f64) -> f64 {
    x.sqrt()
}

fn number(value: &Value) -> Result<f64> {
    match value {
        Value::Number(x) if x.is_finite() => Ok(*x),
        Value::Int(i) => Ok(f64::from(*i)),
        Value::Long(_) => Err("i64 requires explicit f64 conversion"),
        _ => Err("expected finite f64 or i32 values"),
    }
}

fn snapshot(value: &Value) -> Result<Vec<f64>> {
    let values = value
        .array_elements()
        .ok_or("expected a flat numeric array")?;
    if values.len() > matrix::MAX_ELEMENTS {
        return Err("numeric array exceeds 1048576 elements");
    }
    values.iter().map(number).collect()
}

impl Inputs for &[Value] {
    fn snapshot(&self, i: usize) -> Result<Vec<f64>> {
        snapshot(&self[i])
    }
    fn int(&self, i: usize) -> Option<i32> {
        if let Value::Int(n) = self[i] {
            Some(n)
        } else {
            None
        }
    }
    fn number(&self, i: usize) -> Result<f64> {
        number(&self[i])
    }
}

impl Op {
    pub(super) fn call(
        self,
        args: &[Value],
        pos: Pos,
        undo: &ArrayConstraintUndo,
    ) -> VmResult<Value> {
        let array = |v: Vec<f64>| undo.array(v.into_iter().map(Value::Number).collect());
        let result = self
            .run(&args)
            .map_err(|reason| pos.error(format!("{}: {reason}", self.name())))?;
        Ok(match result {
            Output::Scalar(x) => Value::Number(x),
            Output::Vector(v) => array(v),
            Output::Spectrum(re, im) => Value::object(
                vec!["real".into(), "imag".into()],
                vec![array(re), array(im)],
            ),
        })
    }
}

#[cfg(test)]
mod tests;

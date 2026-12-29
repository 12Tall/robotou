//! VM regular expressions. Programs are immutable and each call owns its
//! search state. Only the API boundary translates scalar offsets to bytes.
mod runtime;
pub(crate) use runtime::Op;
pub use runtime::Program;

use super::Builtin;
use crate::lexer::{Pos, Result as VmResult};
use crate::value::{ArrayConstraintUndo, Type, Value};
use std::rc::Rc;

pub(super) const EXPORTS: &[Builtin] = &[
    Builtin::Regex(Op::Compile),
    Builtin::Regex(Op::Test),
    Builtin::Regex(Op::Find),
    Builtin::Regex(Op::FindAll),
    Builtin::Regex(Op::Replace),
    Builtin::Regex(Op::ReplaceAll),
];

impl Op {
    pub(super) fn signature(self) -> (&'static [Type], Type) {
        use Type::{Bool, Dynamic, Regex, String};
        match self {
            Self::Compile => (&[String], Regex),
            Self::Test => (&[Dynamic, String], Bool),
            Self::Find | Self::FindAll => (&[Dynamic, String], Dynamic),
            Self::Replace | Self::ReplaceAll => (&[Dynamic, String, String], String),
        }
    }

    pub(super) fn call(
        self,
        args: &[Value],
        pos: Pos,
        mut undo: &ArrayConstraintUndo,
    ) -> VmResult<Value> {
        self.run(args, &mut undo).map_err(|msg| pos.error(msg))
    }
}

impl runtime::Sink for &ArrayConstraintUndo {
    type Value = Value;
    fn text(value: &Value) -> Option<&str> {
        if let Value::Text(s) = value {
            Some(s)
        } else {
            None
        }
    }
    fn pattern(value: &Value) -> Option<&Program> {
        if let Value::Regex(p) = value {
            Some(p)
        } else {
            None
        }
    }
    fn compiled(&mut self, p: Program) -> Value {
        Value::Regex(Rc::new(p))
    }
    fn int(n: i32) -> Value {
        Value::Int(n)
    }
    fn null() -> Value {
        Value::Null
    }
    fn boolean(&mut self, b: bool) -> Value {
        Value::Bool(b)
    }
    fn string(&mut self, s: &str) -> Value {
        Value::Text(s.into())
    }
    fn array(
        &mut self,
        values: impl IntoIterator<Item = Value, IntoIter: ExactSizeIterator>,
    ) -> Value {
        ArrayConstraintUndo::array(self, values.into_iter().collect())
    }
    fn record(&mut self, fields: [(&str, Value); 5]) -> Value {
        let (keys, values) = fields.into_iter().map(|(k, v)| (k.to_owned(), v)).unzip();
        Value::object(keys, values)
    }
}

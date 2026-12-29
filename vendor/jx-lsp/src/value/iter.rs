//! Private VM cursors. The loop owns the source, never a borrow across user code.
use super::{ArrayRef, Pos, Rc, Result, Value};

pub(crate) enum Cursor {
    Range(std::ops::Range<i32>),
    Array(ArrayRef, std::ops::Range<usize>),
    Text(Rc<str>, usize), // byte offset, always on a scalar boundary
}

impl Cursor {
    pub(crate) fn new(source: Value, end: Option<Value>, pos: Pos) -> Result<Self> {
        match (source, end) {
            (Value::Int(start), Some(Value::Int(end))) => Ok(Self::Range(start..end)),
            (_, Some(_)) => Err(pos.error("range endpoints must be i32")),
            (Value::Array(array), None) => {
                let limit = array.borrow().elements.len();
                Ok(Self::Array(array, 0..limit))
            }
            (Value::Text(text), None) => Ok(Self::Text(text, 0)),
            _ => Err(pos.error("for in expects an array, string or i32 range")),
        }
    }

    pub(crate) fn next(&mut self) -> Option<Value> {
        match self {
            Self::Range(range) => range.next().map(Value::Int),
            Self::Array(array, indices) => {
                let i = indices.next()?;
                array.borrow().elements.get(i).cloned()
            }
            Self::Text(text, offset) => {
                let start = *offset;
                *offset += text[start..].chars().next()?.len_utf8();
                Some(Value::Text(text[start..*offset].into()))
            }
        }
    }
}

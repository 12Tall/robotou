use super::{ObjectLayout, Value};
use crate::stdlib::compare::{DeepValue, Pair};
use std::rc::Rc;

impl DeepValue for Value {
    fn pair(&self, other: &Self) -> Pair {
        let (left, right, len) = match (self, other) {
            (Self::Array(a), Self::Array(b)) => {
                let len = a.borrow().elements.len();
                if len != b.borrow().elements.len() {
                    return Pair::Leaf(false);
                }
                (Rc::as_ptr(a) as usize, Rc::as_ptr(b) as usize, len)
            }
            (Self::Object(a), Self::Object(b)) => {
                let len = a.borrow().values.len();
                if self.struct_id() != other.struct_id() || len != b.borrow().values.len() {
                    return Pair::Leaf(false);
                }
                (Rc::as_ptr(a) as usize, Rc::as_ptr(b) as usize, len)
            }
            _ => return Pair::Leaf(self.strict_eq(other)),
        };
        Pair::Branch { left, right, len }
    }

    fn child(&self, other: &Self, index: usize) -> Option<(Self, Self)> {
        match (self, other) {
            (Self::Array(a), Self::Array(b)) => Some((
                a.borrow().elements[index].clone(),
                b.borrow().elements[index].clone(),
            )),
            (Self::Object(a), Self::Object(b)) => {
                let a = a.borrow();
                let b = b.borrow();
                let right = match &a.layout {
                    ObjectLayout::Struct(_) => index,
                    ObjectLayout::Dynamic(fields) | ObjectLayout::Json(fields) => {
                        b.fields().slot(&fields.names[index])?
                    }
                };
                Some((a.values[index].clone(), b.values[right].clone()))
            }
            _ => unreachable!("scalar comparison has no children"),
        }
    }
}

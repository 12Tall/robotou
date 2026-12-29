//! Internal scoped-loan call contract shared by the VM and strict AOT.
use crate::lexer::{Pos, Result};
use crate::syntax::{CallArgs, Expr, Expression};
use crate::value::Value;
use std::rc::Rc;

pub(crate) const SCALAR_ERROR: &str =
    "slot borrow requires a scalar value; use &array[index] for elements";
pub(crate) const ARRAY_ERROR: &str = "loan target must be an array of i32";
pub(crate) const INDEX_ERROR: &str = "loan index must be i32";
pub(crate) const RANGE_ERROR: &str =
    "borrow range out of bounds: expected 0 <= start <= end <= length";
pub(crate) const OFFSET_ERROR: &str = "borrow range index out of bounds";

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Scalar,
    Index,
    Range,
    Offset,
    // Each array is followed by one index or two half-open bounds.
    Guard { left: bool, right: bool },
    Move,
    FieldGuard,
}

impl Kind {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "#loan_scalar" => Some(Self::Scalar),
            "#loan_index" => Some(Self::Index),
            "#loan_range" => Some(Self::Range),
            "#loan_offset" => Some(Self::Offset),
            "#loan_guard" => Some(Self::Guard {
                left: false,
                right: false,
            }),
            "#loan_range_point" => Some(Self::Guard {
                left: true,
                right: false,
            }),
            "#loan_point_range" => Some(Self::Guard {
                left: false,
                right: true,
            }),
            "#loan_ranges" => Some(Self::Guard {
                left: true,
                right: true,
            }),
            "#loan_move" => Some(Self::Move),
            "#loan_field_guard" => Some(Self::FieldGuard),
            _ => None,
        }
    }

    pub(crate) fn arity(self) -> usize {
        match self {
            Self::Scalar => 1,
            Self::Index | Self::Move | Self::FieldGuard => 2,
            Self::Range | Self::Offset => 3,
            Self::Guard { left, right } => 4 + usize::from(left) + usize::from(right),
        }
    }

    pub(crate) fn is_index(self, operand: usize) -> bool {
        match self {
            Self::Index | Self::Range => operand != 0,
            Self::Offset => true,
            Self::Guard { left, .. } => operand != 0 && operand != 2 + usize::from(left),
            _ => false,
        }
    }

    // Keep the diagnostic literal out of the executable operands.
    pub(crate) fn operands(self, args: &CallArgs, pos: Pos) -> Result<(&[Expr], Option<&Rc<str>>)> {
        let values = args.values.as_slice();
        if args.named.is_empty() {
            if matches!(self, Self::Guard { .. } | Self::Move | Self::FieldGuard) {
                if let Some((last, operands)) = values.split_last()
                    && operands.len() == self.arity()
                    && let Expression::Literal(Value::Text(message)) = &last.kind
                {
                    return Ok((operands, Some(message)));
                }
            } else if values.len() == self.arity() {
                return Ok((values, None));
            }
        }
        Err(pos.error("invalid internal loan call"))
    }

    pub(super) fn conflict(self, values: &[Value], pos: Pos) -> Result<bool> {
        let (a, b) = match self {
            Self::Guard { left, .. } => {
                let (old, new) = values.split_at(2 + usize::from(left));
                let bounds = |place: &[Value]| match place {
                    [_, Value::Int(i)] => Ok((i64::from(*i), i64::from(*i) + 1)),
                    [_, Value::Int(i), Value::Int(j)] => Ok((i64::from(*i), i64::from(*j))),
                    _ => Err(pos.error(INDEX_ERROR)),
                };
                let (lo, hi) = bounds(old)?;
                let (start, end) = bounds(new)?;
                if lo.max(start) >= hi.min(end) {
                    return Ok(false);
                }
                (&old[0], &new[0])
            }
            Self::Move | Self::FieldGuard => (&values[0], &values[1]),
            _ => unreachable!("loan comparison kind"),
        };
        Ok(match (self, a, b) {
            (Self::FieldGuard, Value::Object(x), Value::Object(y)) => Rc::ptr_eq(x, y),
            (Self::Guard { .. } | Self::Move, Value::Array(x), Value::Array(y)) => Rc::ptr_eq(x, y),
            _ => false,
        })
    }
}

//! Native JSON for dynamic JX values. Both directions bound nesting, total
//! value visits and bytes, including repeated visits to shared subtrees.
use super::{
    ArrayConstraintUndo, FieldNames, ObjectData, ObjectLayout, StructDef, StructId, Type, Value,
};
use crate::lexer::{Pos, Result};
use std::{cell::RefCell, collections::HashMap, rc::Rc};

#[path = "json_syntax.rs"]
mod syntax;
use syntax::{Atom, Sink};
pub(crate) use syntax::{MAX_BYTES, MAX_DEPTH, MAX_VALUES};
type Layouts = HashMap<StructId, Rc<StructDef>>;

pub(crate) fn call(
    name: &str,
    args: &[Value],
    target: Option<&Type>,
    pos: Pos,
    undo: &mut ArrayConstraintUndo,
    layouts: impl FnOnce() -> Layouts,
) -> Result<Value> {
    match (name, args) {
        ("parse", [Value::Text(input)]) => {
            let mut value = parse(input, pos, undo)?;
            if let Some(ty) = target {
                let mut leaf = ty;
                while let Type::Array(inner, _) | Type::DynArray(inner) = leaf {
                    leaf = inner;
                }
                if matches!(leaf, Type::Struct(_)) {
                    bind(&mut value, ty, &layouts(), pos, undo)?;
                }
            }
            Ok(value)
        }
        ("parse", _) => Err(pos.error("JSON.parse expects one string")),
        ("has", [Value::Object(obj), Value::Text(key)]) => {
            let data = obj.borrow();
            if let ObjectLayout::Struct(def) = &data.layout
                && (super::closure_interface(&def.name).is_some() || super::private_field(key))
            {
                return Ok(Value::Bool(false));
            }
            Ok(Value::Bool(data.fields().slot(key).is_some()))
        }
        ("has", _) => Err(pos.error("JSON.has expects an object and a string key")),
        ("stringify", [value]) => stringify(value, pos),
        ("stringify", _) => Err(pos.error("JSON.stringify expects one value")),
        _ => Err(pos.error(format!("unknown JSON method '{name}'"))),
    }
}

// Only fresh, unaliased JSON trees may acquire a nominal layout. Do not
// extend ordinary casts to convert arbitrary dynamic objects into structs.
fn bind(
    value: &mut Value,
    ty: &Type,
    layouts: &Layouts,
    pos: Pos,
    undo: &mut ArrayConstraintUndo,
) -> Result<()> {
    match (ty, &*value) {
        (Type::Struct(id), Value::Object(obj)) => {
            let def = layouts
                .get(id)
                .filter(|d| !d.is_class && !d.is_interface)
                .ok_or_else(|| pos.error("JSON.parse requires a plain struct target"))?;
            let data = obj.borrow();
            let mut fields = Vec::with_capacity(data.values.len());
            for (slot, name) in def.field_names().iter().enumerate() {
                let i = data.fields().slot(name).ok_or_else(|| {
                    pos.error(format!("JSON.parse missing field '{}.{name}'", def.name))
                })?;
                let mut field = data.values[i].clone();
                bind(&mut field, &def.field_types()[slot], layouts, pos, undo)?;
                fields.push((slot, pos, field));
            }
            if fields.len() != data.values.len() {
                return Err(pos.error(format!("JSON.parse unexpected field for '{}'", def.name)));
            }
            drop(data);
            *value = Value::structure(Rc::clone(def), fields.into_iter(), undo)?;
        }
        (Type::DynArray(inner) | Type::Array(inner, _), Value::Array(arr)) => {
            for child in &mut arr.borrow_mut().elements {
                bind(child, inner, layouts, pos, undo)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn parse(input: &str, pos: Pos, undo: &ArrayConstraintUndo) -> Result<Value> {
    if input.len() > MAX_BYTES {
        return Err(pos.error("JSON input exceeds 16 MiB"));
    }
    let mut tree = Tree {
        undo,
        text: String::new(),
        stack: Vec::new(),
        root: None,
    };
    syntax::read(input, &mut tree)
        .map_err(|(at, msg)| pos.error(format!("JSON.parse at byte {at}: {msg}")))?;
    Ok(tree.root.expect("complete JSON value"))
}
struct Tree<'a> {
    undo: &'a ArrayConstraintUndo,
    text: String,
    stack: Vec<(Option<FieldNames>, Vec<Value>)>,
    root: Option<Value>,
}
impl Tree<'_> {
    fn push(&mut self, value: Value) {
        if let Some((_, items)) = self.stack.last_mut() {
            items.push(value)
        } else {
            self.root = Some(value)
        }
    }
}
impl Sink for Tree<'_> {
    fn part(&mut self, text: &str) {
        self.text.push_str(text)
    }
    fn key(&mut self) -> bool {
        let fields = self.stack.last_mut().unwrap().0.as_mut().unwrap();
        if fields.slot(&self.text).is_some() {
            return false;
        }
        fields.append(&self.text);
        self.text.clear();
        true
    }
    fn atom(&mut self, value: Atom) {
        let value = match value {
            Atom::Text => Value::Text(std::mem::take(&mut self.text).into()),
            Atom::Null => Value::Null,
            Atom::Bool(b) => Value::Bool(b),
            Atom::Int(n) => Value::Int(n),
            Atom::Long(n) => Value::Long(n),
            Atom::Number(n) => Value::Number(n),
        };
        self.push(value);
    }
    fn open(&mut self, object: bool) {
        self.stack
            .push((object.then(|| FieldNames::new(Vec::new())), Vec::new()))
    }
    fn close(&mut self) {
        let (fields, values) = self.stack.pop().unwrap();
        self.push(match fields {
            Some(fields) => Value::Object(Rc::new(RefCell::new(ObjectData {
                layout: ObjectLayout::Json(fields),
                values,
            }))),
            None => self.undo.array(values),
        })
    }
}

use std::fmt::{self, Write};

fn stringify(value: &Value, pos: Pos) -> Result<Value> {
    let mut writer = Writer {
        out: String::new(),
        remaining: MAX_VALUES,
        pos,
    };
    writer.value(value, 0)?;
    Ok(Value::Text(writer.out.into()))
}

struct Writer {
    out: String,
    remaining: usize,
    pos: Pos,
}

impl Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.len() > MAX_BYTES - self.out.len() {
            return Err(fmt::Error);
        }
        self.out.push_str(s);
        Ok(())
    }
}

impl Writer {
    fn value(&mut self, v: &Value, depth: usize) -> Result<()> {
        let pos = self.pos;
        let too_long = |_| pos.error("JSON output exceeds 16 MiB");
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| pos.error("JSON.stringify value limit exceeded"))?;
        match v {
            Value::Null => self.write_str("null"),
            Value::Bool(b) => write!(self, "{b}"),
            Value::Int(n) => write!(self, "{n}"),
            Value::Long(n) => write!(self, "{n}"),
            Value::ULong(n) => write!(self, "{n}"),
            // Debug keeps a decimal point or exponent, even for integral
            // floats outside i64, and preserves the sign of negative zero.
            Value::Number(n) if n.is_finite() => write!(self, "{n:?}"),
            Value::Number(_) => return Err(pos.error("JSON.stringify expects finite numbers")),
            Value::Text(s) => crate::diagnostic::write_quoted(self, s),
            Value::Array(_) | Value::Object(_) if depth >= MAX_DEPTH => {
                return Err(pos.error("JSON.stringify nesting limit exceeded"));
            }
            Value::Array(arr) => {
                self.write_char('[').map_err(too_long)?;
                for (i, item) in arr.borrow().elements.iter().enumerate() {
                    if i > 0 {
                        self.write_char(',').map_err(too_long)?;
                    }
                    self.value(item, depth + 1)?;
                }
                self.write_char(']')
            }
            Value::Object(obj) => {
                let data = obj.borrow();
                let names = &data.fields().names;
                if let ObjectLayout::Struct(def) = &data.layout
                    && (super::closure_interface(&def.name).is_some()
                        || names.iter().any(|name| super::private_field(name)))
                {
                    return Err(pos.error("JSON.stringify does not support private fields"));
                }
                self.write_char('{').map_err(too_long)?;
                for (i, (name, item)) in names.iter().zip(&data.values).enumerate() {
                    if i > 0 {
                        self.write_char(',').map_err(too_long)?;
                    }
                    crate::diagnostic::write_quoted(self, name).map_err(too_long)?;
                    self.write_char(':').map_err(too_long)?;
                    self.value(item, depth + 1)?;
                }
                self.write_char('}')
            }
            _ => return Err(pos.error("JSON.stringify unsupported value")),
        }
        .map_err(too_long)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const POS: Pos = Pos { line: 1, col: 1 };

    #[test]
    fn byte_budget_counts_whitespace_and_escaped_output() {
        let undo = ArrayConstraintUndo::default();
        let mut text = " ".repeat(MAX_BYTES - 1);
        text.push('0');
        assert_eq!(parse(&text, POS, &undo).unwrap(), Value::Int(0));
        text.push(' ');
        assert!(
            parse(&text, POS, &undo)
                .unwrap_err()
                .message
                .contains("input exceeds")
        );
        let escaped = Value::Text("\n".repeat(MAX_BYTES / 6 + 1).into());
        assert!(
            stringify(&escaped, POS)
                .unwrap_err()
                .message
                .contains("output exceeds")
        );
    }

    #[test]
    fn visit_budget_counts_the_container_and_every_child() {
        let undo = ArrayConstraintUndo::default();
        let text = format!("[{}0]", "0,".repeat(MAX_VALUES - 1));
        assert!(
            parse(&text, POS, &undo)
                .unwrap_err()
                .message
                .contains("value limit exceeded")
        );
    }
}

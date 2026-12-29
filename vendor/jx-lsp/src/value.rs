mod compare;
mod iter;
pub(crate) mod json;
use crate::lexer::{Pos, Result};
pub(crate) use iter::Cursor;
use std::{
    cell::{Ref, RefCell},
    collections::{HashMap, HashSet},
    fmt,
    rc::{Rc, Weak},
};

#[derive(Clone, Debug, PartialEq)]
pub enum Type {
    Nullable(Box<Type>),
    Dynamic,
    I32,
    I64,
    // Unsigned 64-bit integer: the full range, never carried by i64 or f64.
    U64,
    Number,
    Bool,
    String,
    // Opaque, inferred types supplied by standard modules, not source names.
    Buffer,
    Lease,
    TaskSlot,
    Ticket,
    Work,
    Socket,
    Regex,
    Device,
    Kernel, // compiler-only argument of startMap
    Array(Box<Type>, usize),
    DynArray(Box<Type>),
    Named(String), // Unresolved source annotation; resolved before execution.
    Struct(StructId),
}

// These are checked conversion targets, not storage types. Keep the entire
// unsigned domain in an existing signed carrier, including u32's high bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unsigned {
    U8,
    U16,
    U32,
}

impl Unsigned {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name {
            "u8" => Some(Self::U8),
            "u16" => Some(Self::U16),
            "u32" => Some(Self::U32),
            _ => None,
        }
    }

    pub(crate) fn carrier(self) -> Type {
        match self {
            Self::U8 | Self::U16 => Type::I32,
            Self::U32 => Type::I64,
        }
    }

    pub(crate) fn max(self) -> i64 {
        match self {
            Self::U8 => u8::MAX.into(),
            Self::U16 => u16::MAX.into(),
            Self::U32 => u32::MAX.into(),
        }
    }

    pub(crate) fn error(self) -> &'static str {
        match self {
            Self::U8 => "expected an in-range u8 integer",
            Self::U16 => "expected an in-range u16 integer",
            Self::U32 => "expected an in-range u32 integer",
        }
    }

    pub(crate) fn convert(self, value: &Value, pos: Pos) -> Result<Value> {
        let n = match value {
            Value::Int(n) => i64::from(*n),
            Value::Long(n) => *n,
            Value::ULong(n) => i64::try_from(*n).map_err(|_| pos.error(self.error()))?,
            // Every in-range value is exactly representable as f64.
            Value::Number(n) if n.is_finite() && n.fract() == 0.0 => *n as i64,
            _ => return Err(pos.error(self.error())),
        };
        if !(0..=self.max()).contains(&n) {
            return Err(pos.error(self.error()));
        }
        Ok(match self {
            Self::U8 | Self::U16 => Value::Int(n as i32),
            Self::U32 => Value::Long(n),
        })
    }
}

impl Type {
    pub(crate) const NUMERIC_CONVERSIONS: [&'static str; 7] =
        ["i32", "i64", "f64", "u8", "u16", "u32", "u64"];

    pub(crate) fn numeric_target(name: &str) -> Option<Self> {
        // Inherited defaults retain the builtin from their defining module.
        let name = name.strip_prefix('#').unwrap_or(name);
        match name {
            "i32" => Some(Self::I32),
            "i64" => Some(Self::I64),
            "f64" => Some(Self::Number),
            "u64" => Some(Self::U64),
            _ => Unsigned::parse(name).map(Unsigned::carrier),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StructId(pub usize);

pub const COMPONENT_PREFIX: &str = "#component:";

// Private fields still participate in reachability, cycle checks and drop.
// Only the three display paths skip them.
pub(crate) fn private_field(name: &str) -> bool {
    name.starts_with(COMPONENT_PREFIX)
        || name.starts_with("#capture@")
        || name.starts_with("#collection@")
}

pub(crate) fn closure_interface(name: &str) -> Option<&str> {
    name.strip_prefix("Closure@")?
        .split_once('@')
        .map(|(interface, _)| interface)
}

pub(crate) fn capture_layout(name: &str) -> bool {
    name.starts_with("Cell@") || closure_interface(name).is_some()
}

pub(crate) fn record_label(name: &str) -> std::borrow::Cow<'_, str> {
    match closure_interface(name) {
        Some(interface) => format!("fn {interface}").into(),
        None => name.into(),
    }
}

#[derive(Debug)]
pub struct StructDef {
    pub id: StructId,
    pub name: String,
    pub is_interface: bool,
    pub is_class: bool,
    // Nominal class chain followed by implemented interface IDs (VM casts).
    pub ancestors: Vec<StructId>,
    fields: FieldNames,
    types: Vec<Type>,
}

impl StructDef {
    pub fn new(id: StructId, name: String, fields: Vec<(String, Type)>) -> Self {
        let (names, types) = fields.into_iter().unzip();
        Self {
            id,
            name,
            is_interface: false,
            is_class: false,
            ancestors: Vec::new(),
            fields: FieldNames::new(names),
            types,
        }
    }

    fn is_a(&self, expected: StructId) -> bool {
        self.id == expected || self.ancestors.contains(&expected)
    }

    pub fn slot(&self, name: &str) -> Option<usize> {
        self.fields.slot(name)
    }

    pub fn field_names(&self) -> &[String] {
        &self.fields.names
    }

    pub fn field_types(&self) -> &[Type] {
        &self.types
    }

    pub(crate) fn resolve_capture(&mut self, slot: usize, ty: Type) {
        debug_assert_eq!(self.types[slot], Type::Dynamic);
        self.types[slot] = ty;
    }
}

pub enum ArrayMethod {
    Push,
    Pop,
}

pub enum StringMethod {
    Slice,
    IndexOf,
}

pub enum BuiltinMethod {
    Array(ArrayMethod),
    String(StringMethod),
}

impl BuiltinMethod {
    pub fn resolve(name: &str, argc: usize, pos: Pos) -> Result<Self> {
        let (method, expected) = match name {
            "push" => (Self::Array(ArrayMethod::Push), 1),
            "pop" => (Self::Array(ArrayMethod::Pop), 0),
            "slice" => (Self::String(StringMethod::Slice), 2),
            "indexOf" => (Self::String(StringMethod::IndexOf), 1),
            "call" => return Err(pos.error("value is not callable")),
            _ => return Err(pos.error(format!("method '{name}' not found"))),
        };
        if argc != expected {
            return Err(pos.error(format!("'{name}' expects {expected} arguments, got {argc}")));
        }
        Ok(method)
    }
}

// Decode the parser's spelling once when emitting VM bytecode, not on every
// visit to the instruction. The operands still select integer or dynamic rules.
#[derive(Clone, Copy, PartialEq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    Ushr,
}

pub(crate) const U64_EXPECTED: &str = "expected an in-range u64 integer";
pub(crate) const U64_BACKEND: &str =
    "u64 requires the VM or the JX backend for x86-64 Linux; this backend cannot build it";

pub const RESTRICTED_ARITHMETIC: &str =
    "operator overloads are not allowed in updates or restricted borrow expressions";

impl BinaryOp {
    pub fn decode(op: &str) -> Self {
        match op {
            "+" | "#loan_add" => Self::Add,
            "-" => Self::Sub,
            "*" => Self::Mul,
            "/" => Self::Div,
            "%" => Self::Rem,
            "==" => Self::Eq,
            "!=" => Self::Ne,
            "<" => Self::Lt,
            "<=" => Self::Le,
            ">" => Self::Gt,
            ">=" => Self::Ge,
            "&" => Self::And,
            "|" => Self::Or,
            "^" => Self::Xor,
            "<<" => Self::Shl,
            ">>" => Self::Shr,
            ">>>" => Self::Ushr,
            _ => unreachable!("unexpected binary operator {op}"),
        }
    }

    #[inline]
    fn integers(self, x: i32, y: i32, pos: Pos) -> Result<Value> {
        use Value::{Bool, Int, Number};
        let checked = match self {
            Self::Add => x.checked_add(y),
            Self::Sub => x.checked_sub(y),
            Self::Mul => x.checked_mul(y),
            Self::Div => return Ok(Number(f64::from(x) / f64::from(y))),
            Self::Rem if y == 0 => return Err(pos.error("remainder by zero")),
            Self::Rem => x.checked_rem(y),
            Self::Eq => return Ok(Bool(x == y)),
            Self::Ne => return Ok(Bool(x != y)),
            Self::Lt => return Ok(Bool(x < y)),
            Self::Le => return Ok(Bool(x <= y)),
            Self::Gt => return Ok(Bool(x > y)),
            Self::Ge => return Ok(Bool(x >= y)),
            Self::And => return Ok(Int(x & y)),
            Self::Or => return Ok(Int(x | y)),
            Self::Xor => return Ok(Int(x ^ y)),
            _ if y as u32 >= i32::BITS => return Err(pos.error("shift count must be in 0..31")),
            Self::Shl => return Ok(Int(x << y)),
            Self::Shr => return Ok(Int(x >> y)),
            Self::Ushr => return Ok(Int(((x as u32) >> y) as i32)),
        };
        checked.map(Int).ok_or_else(|| pos.error("i32 overflow"))
    }

    #[inline]
    fn long_integers(self, x: i64, y: i64, pos: Pos) -> Result<Value> {
        use Value::{Bool, Long};
        let checked = match self {
            Self::Add => x.checked_add(y),
            Self::Sub => x.checked_sub(y),
            Self::Mul => x.checked_mul(y),
            Self::Div => return Err(pos.error("i64 and f64 require an explicit conversion")),
            Self::Rem if y == 0 => return Err(pos.error("remainder by zero")),
            Self::Rem => return Ok(Long(if x == i64::MIN && y == -1 { 0 } else { x % y })),
            Self::Eq => return Ok(Bool(x == y)),
            Self::Ne => return Ok(Bool(x != y)),
            Self::Lt => return Ok(Bool(x < y)),
            Self::Le => return Ok(Bool(x <= y)),
            Self::Gt => return Ok(Bool(x > y)),
            Self::Ge => return Ok(Bool(x >= y)),
            Self::And => return Ok(Long(x & y)),
            Self::Or => return Ok(Long(x | y)),
            Self::Xor => return Ok(Long(x ^ y)),
            _ if y as u64 >= i64::BITS as u64 => {
                return Err(pos.error("shift count must be in 0..63"));
            }
            Self::Shl => return Ok(Long(x << y)),
            Self::Shr => return Ok(Long(x >> y)),
            Self::Ushr => return Ok(Long(((x as u64) >> y) as i64)),
        };
        checked.map(Long).ok_or_else(|| pos.error("i64 overflow"))
    }

    #[inline]
    fn unsigned(self, x: u64, y: u64, pos: Pos) -> Result<Value> {
        use Value::{Bool, ULong};
        let checked = match self {
            Self::Add => x.checked_add(y),
            Self::Sub => {
                return x
                    .checked_sub(y)
                    .map(ULong)
                    .ok_or_else(|| pos.error("u64 underflow"));
            }
            Self::Mul => x.checked_mul(y),
            Self::Div => return Err(pos.error("u64 and f64 require an explicit conversion")),
            Self::Rem if y == 0 => return Err(pos.error("remainder by zero")),
            Self::Rem => return Ok(ULong(x % y)),
            Self::Eq => return Ok(Bool(x == y)),
            Self::Ne => return Ok(Bool(x != y)),
            Self::Lt => return Ok(Bool(x < y)),
            Self::Le => return Ok(Bool(x <= y)),
            Self::Gt => return Ok(Bool(x > y)),
            Self::Ge => return Ok(Bool(x >= y)),
            Self::And => return Ok(ULong(x & y)),
            Self::Or => return Ok(ULong(x | y)),
            Self::Xor => return Ok(ULong(x ^ y)),
            _ if y >= u64::from(u64::BITS) => {
                return Err(pos.error("shift count must be in 0..63"));
            }
            Self::Shl => return Ok(ULong(x << y)),
            // Both right shifts fill with zeros: there is no sign bit.
            Self::Shr | Self::Ushr => return Ok(ULong(x >> y)),
        };
        checked.map(ULong).ok_or_else(|| pos.error("u64 overflow"))
    }
}

/// Which operand of a binary operation is a non-negative integer literal.
/// Next to a u64 such a literal is a u64; any other mix needs a conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Literal {
    Neither,
    Left,
    Right,
}

#[derive(Clone, Debug)]
pub enum Value {
    Null,
    JsonNamespace,
    Int(i32),
    Long(i64),
    ULong(u64),
    Number(f64),
    Bool(bool),
    Text(Rc<str>),
    Buffer(crate::stdlib::resource::Buffer),
    Lease(crate::stdlib::resource::Lease),
    TaskSlot(crate::stdlib::task::Slot),
    Ticket(crate::stdlib::task::Ticket),
    Work(crate::stdlib::worker::Work),
    Socket(crate::stdlib::net::Socket),
    Regex(Rc<crate::stdlib::regex::Program>),
    Device(Rc<crate::stdlib::industrial::Bank>),
    Kernel(crate::safety::functions::Kernel),
    Array(ArrayRef),
    Object(ObjectRef),
}

type ArrayRef = Rc<RefCell<ArrayData>>;
type ObjectRef = Rc<RefCell<ObjectData>>;

#[derive(Debug)]
struct FieldNames {
    names: Vec<String>,
    indices: HashMap<String, usize>,
}

impl FieldNames {
    // Small objects only need their ordered names. Promote to a hash index
    // once, keeping the same field slots when a dynamic object grows.
    const LINEAR_LIMIT: usize = 8;

    fn new(names: Vec<String>) -> Self {
        let mut fields = Self {
            names,
            indices: HashMap::new(),
        };
        if fields.names.len() > Self::LINEAR_LIMIT {
            fields.build_index();
        }
        fields
    }

    fn build_index(&mut self) {
        self.indices = self.names.iter().cloned().zip(0..).collect();
    }

    fn slot(&self, name: &str) -> Option<usize> {
        if self.names.len() <= Self::LINEAR_LIMIT {
            self.names.iter().rposition(|field| field == name)
        } else {
            self.indices.get(name).copied()
        }
    }

    fn append(&mut self, name: &str) {
        let slot = self.names.len();
        self.names.push(name.to_owned());
        if slot == Self::LINEAR_LIMIT {
            self.build_index();
        } else if slot > Self::LINEAR_LIMIT {
            self.indices.insert(name.to_owned(), slot);
        }
    }
}

#[derive(Debug)]
enum ObjectLayout {
    Dynamic(FieldNames),
    // JSON keys may be arbitrary strings, including non-identifiers.
    Json(FieldNames),
    Struct(Rc<StructDef>),
}

#[derive(Debug)]
pub struct ObjectData {
    layout: ObjectLayout,
    values: Vec<Value>,
}

impl ObjectData {
    fn fields(&self) -> &FieldNames {
        match &self.layout {
            ObjectLayout::Dynamic(fields) | ObjectLayout::Json(fields) => fields,
            ObjectLayout::Struct(def) => &def.fields,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ArrayKind {
    Fixed(usize),
    Dynamic,
}

#[derive(Debug)]
struct ArrayConstraint {
    element_type: Type,
    kind: ArrayKind,
}

#[derive(Debug)]
pub struct ArrayData {
    created_in: usize,
    elements: Vec<Value>,
    // Once set, the constraint belongs to this object, not to a binding.
    constraint: Option<ArrayConstraint>,
}

enum ContainerRef {
    Array(ArrayRef),
    Object(ObjectRef),
}

#[derive(PartialEq, Eq, Hash)]
enum ContainerId {
    Array(*const RefCell<ArrayData>),
    Object(*const RefCell<ObjectData>),
}

impl ContainerRef {
    fn of(value: &Value) -> Option<Self> {
        match value {
            Value::Array(array) => Some(Self::Array(Rc::clone(array))),
            Value::Object(object) => Some(Self::Object(Rc::clone(object))),
            _ => None,
        }
    }

    fn id(&self) -> ContainerId {
        match self {
            Self::Array(array) => ContainerId::Array(Rc::as_ptr(array)),
            Self::Object(object) => ContainerId::Object(Rc::as_ptr(object)),
        }
    }

    fn children(&self) -> Ref<'_, [Value]> {
        match self {
            Self::Array(array) => Ref::map(array.borrow(), |data| data.elements.as_slice()),
            Self::Object(object) => Ref::map(object.borrow(), |data| data.values.as_slice()),
        }
    }

    // Drain only the last owner, leaving the child empty before its own Drop runs.
    fn into_children(self) -> Vec<Value> {
        match self {
            Self::Array(array) => {
                Rc::into_inner(array).map(|data| std::mem::take(&mut data.into_inner().elements))
            }
            Self::Object(object) => {
                Rc::into_inner(object).map(|data| std::mem::take(&mut data.into_inner().values))
            }
        }
        .unwrap_or_default()
    }
}

fn drop_children(mut children: Vec<Value>) {
    let mut pending = Vec::new();
    loop {
        pending.extend(children.into_iter().filter_map(|child| match child {
            Value::Array(array) => Some(ContainerRef::Array(array)),
            Value::Object(object) => Some(ContainerRef::Object(object)),
            _ => None,
        }));
        let Some(child) = pending.pop() else { break };
        children = child.into_children();
    }
}

impl Drop for ArrayData {
    fn drop(&mut self) {
        drop_children(std::mem::take(&mut self.elements));
    }
}

impl Drop for ObjectData {
    fn drop(&mut self) {
        drop_children(std::mem::take(&mut self.values));
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) | (Self::JsonNamespace, Self::JsonNamespace) => true,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Long(a), Self::Long(b)) => a == b,
            (Self::ULong(a), Self::ULong(b)) => a == b,
            (Self::Number(a), Self::Number(b)) => a == b,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Text(a), Self::Text(b)) => a == b,
            (Self::Buffer(a), Self::Buffer(b)) => a == b,
            (Self::Lease(a), Self::Lease(b)) => a == b,
            (Self::TaskSlot(a), Self::TaskSlot(b)) => a == b,
            (Self::Ticket(a), Self::Ticket(b)) => a == b,
            (Self::Socket(a), Self::Socket(b)) => a == b,
            (Self::Regex(a), Self::Regex(b)) => Rc::ptr_eq(a, b),
            (Self::Device(a), Self::Device(b)) => Rc::ptr_eq(a, b),
            (Self::Work(a), Self::Work(b)) => a == b,
            (Self::Array(a), Self::Array(b)) => Rc::ptr_eq(a, b),
            (Self::Object(a), Self::Object(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("null"),
            Self::JsonNamespace => f.write_str("JSON"),
            Self::Int(n) => write!(f, "{n}"),
            Self::Long(n) => write!(f, "{n}"),
            Self::ULong(n) => write!(f, "{n}"),
            Self::Number(n) if n.is_infinite() => {
                f.write_str(if *n > 0.0 { "Infinity" } else { "-Infinity" })
            }
            Self::Number(n) if *n == 0.0 => f.write_str("0"),
            Self::Number(n) => write!(f, "{n}"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Text(s) => f.write_str(s),
            Self::Buffer(b) => b.fmt(f),
            Self::Lease(l) => l.fmt(f),
            Self::TaskSlot(s) => s.fmt(f),
            Self::Ticket(t) => t.fmt(f),
            Self::Socket(_) => f.write_str("<socket>"),
            Self::Regex(_) => f.write_str("<regex>"),
            Self::Device(_) => f.write_str("<register bank>"),
            Self::Work(w) => w.fmt(f),
            Self::Kernel(_) => f.write_str("<scalar function>"),
            Self::Array(_) | Self::Object(_) => fmt_container(ContainerRef::of(self).unwrap(), f),
        }
    }
}

impl ContainerRef {
    fn fmt_open(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Array(_) => f.write_str("["),
            Self::Object(object) => {
                if let ObjectLayout::Struct(def) = &object.borrow().layout {
                    write!(f, "{} ", record_label(&def.name))?;
                }
                f.write_str("{")
            }
        }
    }

    fn fmt_close(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Array(_) => "]",
            Self::Object(_) => "}",
        })
    }

    fn fmt_item(
        &self,
        index: &mut usize,
        f: &mut fmt::Formatter<'_>,
    ) -> std::result::Result<Option<Value>, fmt::Error> {
        let first = *index == 0;
        // Skip private slots only while formatting. Traversal for cycle
        // detection, constraint rollback and destruction must see all edges.
        if let Self::Object(object) = self {
            let data = object.borrow();
            let names = &data.fields().names;
            while names.get(*index).is_some_and(|n| private_field(n)) {
                *index += 1;
            }
        }
        let children = self.children();
        let Some(item) = children.get(*index) else {
            return Ok(None);
        };
        if !first {
            f.write_str(", ")?;
        }
        if let Self::Object(object) = self {
            write!(f, "{}: ", object.borrow().fields().names[*index])?;
        }
        Ok(Some(item.clone()))
    }
}

fn fmt_container(root: ContainerRef, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    root.fmt_open(f)?;
    // Retain only the next slot per ancestor, without holding RefCell borrows.
    let mut frames = vec![(root, 0)];
    while let Some((container, index)) = frames.last_mut() {
        let Some(item) = container.fmt_item(index, f)? else {
            container.fmt_close(f)?;
            frames.pop();
            continue;
        };
        *index += 1;
        if let Some(child) = ContainerRef::of(&item) {
            child.fmt_open(f)?;
            frames.push((child, 0));
        } else {
            fmt::Display::fmt(&item, f)?;
        }
    }
    Ok(())
}

/// Undo constraints installed on preexisting arrays during one failed VM run,
/// unless a surviving typed position still requires them. Element writes and
/// conversions are not rolled back.
#[derive(Default)]
pub(crate) struct ArrayConstraintUndo {
    run_id: usize,
    entries: Vec<Weak<RefCell<ArrayData>>>,
}

impl ArrayConstraintUndo {
    pub(crate) fn new(run_id: usize) -> Self {
        Self {
            run_id,
            entries: Vec::new(),
        }
    }

    pub(crate) fn array(&self, elements: Vec<Value>) -> Value {
        Value::Array(Rc::new(RefCell::new(ArrayData {
            created_in: self.run_id,
            elements,
            constraint: None,
        })))
    }

    fn record(&mut self, arr: &ArrayRef, previous: &ArrayData) {
        // CastPlan only installs new constraints; it never replaces one.
        debug_assert!(previous.constraint.is_none());
        // Arrays created by the failed run had no prior state to restore.
        if previous.created_in != self.run_id {
            self.entries.push(Rc::downgrade(arr));
        }
    }

    pub(crate) fn restore<'a>(self, roots: impl Iterator<Item = (&'a Value, &'a Type)>) {
        if self.entries.is_empty() {
            return;
        }

        fn requires_constraint(ty: &Type) -> bool {
            matches!(ty, Type::Array(..) | Type::DynArray(_))
        }

        let mut rollback: HashSet<_> = self.entries.iter().map(Weak::as_ptr).collect();
        let mut pending: Vec<_> = roots
            .filter_map(|(value, ty)| Some((ContainerRef::of(value)?, requires_constraint(ty))))
            .collect();
        let mut visited = HashSet::new();
        while let Some((container, required)) = pending.pop() {
            let kept = match &container {
                ContainerRef::Array(arr) if required => rollback.remove(&Rc::as_ptr(arr)),
                _ => false,
            };
            // A typed edge may reach an array previously visited through an
            // untyped alias. Revisit it once to propagate its kept constraint.
            if !visited.insert(container.id()) && !kept {
                continue;
            }
            match container {
                ContainerRef::Array(arr) => {
                    let data = arr.borrow();
                    // A constraint that will be undone cannot require child
                    // constraints, but the children are still reachable.
                    let required = !rollback.contains(&Rc::as_ptr(&arr))
                        && data.constraint.as_ref().is_some_and(|constraint| {
                            requires_constraint(&constraint.element_type)
                        });
                    pending.extend(
                        data.elements
                            .iter()
                            .filter_map(|child| Some((ContainerRef::of(child)?, required))),
                    );
                }
                ContainerRef::Object(object) => {
                    let data = object.borrow();
                    let types = match &data.layout {
                        ObjectLayout::Struct(def) => def.field_types(),
                        ObjectLayout::Dynamic(_) | ObjectLayout::Json(_) => &[],
                    };
                    pending.extend(data.values.iter().enumerate().filter_map(|(i, child)| {
                        Some((
                            ContainerRef::of(child)?,
                            types.get(i).is_some_and(requires_constraint),
                        ))
                    }));
                }
            }
        }

        for arr in self.entries {
            if rollback.contains(&arr.as_ptr())
                && let Some(arr) = arr.upgrade()
            {
                arr.borrow_mut().constraint = None;
            }
        }
    }
}

type StagedArray = (ArrayRef, ArrayData);

/// Stage casts for one type boundary. Drop the plan on error; no shared array
/// changes until every conversion at the boundary has been checked. Allocate
/// an index only when a second distinct array needs conversion.
#[derive(Default)]
enum CastPlan {
    #[default]
    Empty,
    One(StagedArray),
    Many(HashMap<*const RefCell<ArrayData>, StagedArray>),
}

impl CastPlan {
    fn convert(&mut self, value: Value, ty: &Type, pos: Pos) -> Result<Value> {
        match (ty, value) {
            (Type::Nullable(_), Value::Null) => Ok(Value::Null),
            (Type::Nullable(inner), v) => self.convert(v, inner, pos),
            (Type::Dynamic, v)
            | (Type::I32, v @ Value::Int(_))
            | (Type::I64, v @ Value::Long(_))
            | (Type::U64, v @ Value::ULong(_))
            | (Type::Bool, v @ Value::Bool(_))
            | (Type::Buffer, v @ Value::Buffer(_))
            | (Type::Lease, v @ Value::Lease(_))
            | (Type::TaskSlot, v @ Value::TaskSlot(_))
            | (Type::Ticket, v @ Value::Ticket(_))
            | (Type::Socket, v @ Value::Socket(_))
            | (Type::Regex, v @ Value::Regex(_))
            | (Type::Device, v @ Value::Device(_))
            | (Type::Work, v @ Value::Work(_))
            | (Type::Kernel, v @ Value::Kernel(_))
            | (Type::String, v @ Value::Text(_)) => Ok(v),
            (Type::Number, v) => Ok(Value::Number(v.number(pos)?)),
            (Type::I64, Value::Int(n)) => Ok(Value::Long(i64::from(n))),
            (Type::I32, Value::Number(n)) if n == f64::from(n as i32) => Ok(Value::Int(n as i32)),
            (Type::Array(elem_ty, len), Value::Array(arr)) => {
                self.plan_array(&arr, elem_ty, ArrayKind::Fixed(*len), pos)?;
                Ok(Value::Array(arr))
            }
            (Type::DynArray(elem_ty), Value::Array(arr)) => {
                self.plan_array(&arr, elem_ty, ArrayKind::Dynamic, pos)?;
                Ok(Value::Array(arr))
            }
            (Type::Struct(id), Value::Object(object)) if matches!(&object.borrow().layout, ObjectLayout::Struct(def) if def.is_a(*id)) => {
                Ok(Value::Object(object))
            }
            (Type::Struct(_), _) => Err(pos.error("expected matching struct type")),
            (Type::Named(name), _) => Err(pos.error(format!("unknown type '{name}'"))),
            (Type::Array(..) | Type::DynArray(_), _) => Err(pos.error("expected array")),
            (Type::I32, _) => Err(pos.error("expected an in-range i32 integer")),
            (Type::I64, _) => Err(pos.error("expected an in-range i64 integer")),
            (Type::U64, _) => Err(pos.error(U64_EXPECTED)),
            (Type::Bool, _) => Err(pos.error("expected bool")),
            (Type::String, _) => Err(pos.error("expected string")),
            (Type::Buffer, _) => Err(pos.error("expected buffer")),
            (Type::Lease, _) => Err(pos.error("expected buffer lease")),
            (Type::TaskSlot, _) => Err(pos.error("expected task slot")),
            (Type::Ticket, _) => Err(pos.error("expected task ticket")),
            (Type::Socket, _) => Err(pos.error("expected socket")),
            (Type::Regex, _) => Err(pos.error("expected regex")),
            (Type::Device, _) => Err(pos.error("expected register bank")),
            (Type::Work, _) => Err(pos.error("expected worker handle")),
            (Type::Kernel, _) => Err(pos.error("expected scalar function")),
        }
    }

    fn plan_array(
        &mut self,
        arr: &ArrayRef,
        elem_ty: &Type,
        kind: ArrayKind,
        pos: Pos,
    ) -> Result<()> {
        let data = arr.borrow();
        if let ArrayKind::Fixed(len) = kind
            && data.elements.len() != len
        {
            return Err(pos.error(format!(
                "expected array of length {len}, got {}",
                data.elements.len()
            )));
        }
        let id = Rc::as_ptr(arr);
        let constraint = data.constraint.as_ref().or_else(|| {
            let staged = match self {
                Self::One(entry) if Rc::as_ptr(&entry.0) == id => Some(&*entry),
                Self::Many(arrays) => arrays.get(&id),
                _ => None,
            };
            staged.and_then(|(_, data)| data.constraint.as_ref())
        });
        if let Some(existing) = constraint {
            if existing.kind != kind {
                return Err(pos.error(format!(
                    "incompatible array kind: already {:?}, requested {kind:?}",
                    existing.kind
                )));
            }
            if existing.element_type != *elem_ty {
                return Err(pos.error(format!(
                    "incompatible array element type: already {:?}, requested {elem_ty:?}",
                    existing.element_type
                )));
            }
            // Existing writes (or the staged conversion) already validated these elements.
            return Ok(());
        }
        // Array graphs are acyclic, so no descendant can revisit this node
        // before it is staged. Later visits through aliases use the same plan.
        let elements = data
            .elements
            .iter()
            .map(|item| self.convert(item.clone(), elem_ty, pos))
            .collect::<Result<Vec<_>>>()?;
        let entry = (
            Rc::clone(arr),
            ArrayData {
                created_in: data.created_in,
                elements,
                constraint: Some(ArrayConstraint {
                    element_type: elem_ty.clone(),
                    kind,
                }),
            },
        );
        match self {
            Self::Empty => *self = Self::One(entry),
            Self::Many(arrays) => {
                arrays.insert(id, entry);
            }
            Self::One(_) => {
                let Self::One(first) = std::mem::take(self) else {
                    unreachable!()
                };
                *self = Self::Many(HashMap::from([(Rc::as_ptr(&first.0), first), (id, entry)]));
            }
        }
        Ok(())
    }

    fn commit(self, undo: &mut ArrayConstraintUndo) {
        let mut install = |(arr, data): StagedArray| {
            let previous = arr.replace(data);
            undo.record(&arr, &previous);
        };
        match self {
            Self::Empty => (),
            Self::One(entry) => install(entry),
            Self::Many(arrays) => arrays.into_values().for_each(install),
        }
    }
}

fn nonnegative_index(idx: &Value, integer_error: &str, pos: Pos) -> Result<Option<usize>> {
    Ok(match idx {
        Value::Int(i) => usize::try_from(*i).ok(),
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 => {
            // Check the exclusive usize limit before converting; compare the
            // converted index to len exactly. -0.0 maps to zero.
            if *n >= 0.0 && *n < (usize::MAX as f64 + 1.0) {
                Some(*n as usize)
            } else {
                None
            }
        }
        _ => return Err(pos.error(integer_error)),
    })
}

fn checked_index(idx: &Value, len: usize, pos: Pos) -> Result<usize> {
    nonnegative_index(idx, "array index must be an integer", pos)?
        .filter(|i| *i < len)
        .ok_or_else(|| pos.error("index out of bounds"))
}

fn array_item(arr: &ArrayRef, idx: &Value, pos: Pos) -> Result<Value> {
    let data = arr.borrow();
    let i = checked_index(idx, data.elements.len(), pos)?;
    Ok(data.elements[i].clone())
}

impl Value {
    #[cfg(test)]
    fn array(elements: Vec<Self>) -> Self {
        ArrayConstraintUndo::default().array(elements)
    }

    // Only used while the result is still private to the literal. Its
    // operands cannot refer back to it, so copying an edge cannot cycle.
    /// Literal elements next to a u64 become u64, like operands.
    pub(crate) fn adapt_literals(&self, literals: &[usize]) {
        let Self::Array(array) = self else {
            unreachable!()
        };
        let items = &mut array.borrow_mut().elements;
        if !items.iter().any(|v| matches!(v, Self::ULong(_))) {
            return;
        }
        for &i in literals {
            items[i] = match items[i] {
                Self::Int(n @ 0..) => Self::ULong(n as u64),
                Self::Long(n @ 0..) => Self::ULong(n as u64),
                _ => continue,
            };
        }
    }

    /// Test the declared element type of an array, if it has one.
    pub(crate) fn element_type_is(&self, test: impl Fn(&Type) -> bool) -> bool {
        matches!(self, Self::Array(array) if array
            .borrow()
            .constraint
            .as_ref()
            .is_some_and(|c| test(&c.element_type)))
    }

    /// Test the declared type of a struct field, if there is one.
    pub(crate) fn field_type_is(&self, name: &str, test: impl Fn(&Type) -> bool) -> bool {
        let Self::Object(object) = self else {
            return false;
        };
        matches!(&object.borrow().layout, ObjectLayout::Struct(def)
            if def.slot(name).is_some_and(|slot| test(&def.types[slot])))
    }

    pub(crate) fn array_part(&self, value: Self, spread: bool, pos: Pos) -> Result<()> {
        let Self::Array(dst) = self else {
            unreachable!()
        };
        let items = &mut dst.borrow_mut().elements;
        if spread {
            let src = value
                .array_elements()
                .ok_or_else(|| pos.error("array spread requires an array"))?;
            items.extend_from_slice(&src);
        } else {
            items.push(value);
        }
        Ok(())
    }

    pub(crate) fn object_part(&self, key: Option<&str>, value: Self, pos: Pos) -> Result<()> {
        let Self::Object(dst) = self else {
            unreachable!()
        };
        let mut data = dst.borrow_mut();
        let ObjectData {
            layout: ObjectLayout::Dynamic(fields),
            values,
        } = &mut *data
        else {
            unreachable!()
        };
        let mut insert = |key: &str, value| {
            if let Some(i) = fields.slot(key) {
                values[i] = value;
            } else {
                fields.append(key);
                values.push(value);
            }
        };
        if let Some(key) = key {
            insert(key, value);
        } else {
            let error = || pos.error("object spread requires a dynamic object");
            let Self::Object(src) = value else {
                return Err(error());
            };
            let src = src.borrow();
            if matches!(src.layout, ObjectLayout::Struct(_)) {
                return Err(error());
            }
            for (key, v) in src.fields().names.iter().zip(&src.values) {
                insert(key, v.clone());
            }
        }
        Ok(())
    }

    pub(crate) fn pattern_has(&self, field: Option<&str>, index: usize) -> bool {
        match (self, field) {
            (Self::Object(obj), Some(key)) => obj.borrow().fields().slot(key).is_some(),
            (Self::Array(arr), None) => index < arr.borrow().elements.len(),
            _ => unreachable!("pattern parent already checked"),
        }
    }

    pub(crate) fn object_rest(&self, excluded: &[String], pos: Pos) -> Result<Self> {
        let Self::Object(obj) = self else {
            unreachable!()
        };
        let data = obj.borrow();
        if matches!(data.layout, ObjectLayout::Struct(_)) {
            return Err(pos.error("object rest requires a dynamic object"));
        }
        let (keys, values) = data
            .fields()
            .names
            .iter()
            .zip(&data.values)
            .filter(|(key, _)| !excluded.contains(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .unzip();
        Ok(Self::object(keys, values))
    }

    pub fn object(names: Vec<String>, values: Vec<Self>) -> Self {
        Self::Object(Rc::new(RefCell::new(ObjectData {
            layout: ObjectLayout::Dynamic(FieldNames::new(names)),
            values,
        })))
    }

    pub fn structure(
        def: Rc<StructDef>,
        mut fields: impl Iterator<Item = (usize, Pos, Self)>,
        undo: &mut ArrayConstraintUndo,
    ) -> Result<Self> {
        let mut values = vec![Self::Null; def.types.len()];
        for (slot, pos, value) in fields.by_ref() {
            if value.cast_is_noop(&def.types[slot]) {
                values[slot] = value;
            } else {
                // Stage the whole suffix in input order so shared arrays see
                // a single boundary and no conversion commits on error.
                let mut plan = CastPlan::default();
                values[slot] = plan.convert(value, &def.types[slot], pos)?;
                for (slot, pos, value) in fields {
                    values[slot] = plan.convert(value, &def.types[slot], pos)?;
                }
                plan.commit(undo);
                break;
            }
        }
        Ok(Self::Object(Rc::new(RefCell::new(ObjectData {
            layout: ObjectLayout::Struct(def),
            values,
        }))))
    }

    fn cast_is_noop(&self, ty: &Type) -> bool {
        match (self, ty) {
            (_, Type::Dynamic)
            | (Self::Int(_), Type::I32)
            | (Self::Long(_), Type::I64)
            | (Self::ULong(_), Type::U64)
            | (Self::Number(_), Type::Number)
            | (Self::Bool(_), Type::Bool)
            | (Self::Buffer(_), Type::Buffer)
            | (Self::Lease(_), Type::Lease)
            | (Self::TaskSlot(_), Type::TaskSlot)
            | (Self::Ticket(_), Type::Ticket)
            | (Self::Socket(_), Type::Socket)
            | (Self::Regex(_), Type::Regex)
            | (Self::Device(_), Type::Device)
            | (Self::Work(_), Type::Work)
            | (Self::Kernel(_), Type::Kernel)
            | (Self::Text(_), Type::String) => true,
            (Self::Object(object), Type::Struct(id)) => {
                matches!(&object.borrow().layout, ObjectLayout::Struct(def) if def.is_a(*id))
            }
            // Typed arrays still need the plan's constraint checks.
            _ => false,
        }
    }

    pub fn cast(self, ty: &Type, pos: Pos, undo: &mut ArrayConstraintUndo) -> Result<Self> {
        if self.cast_is_noop(ty) {
            return Ok(self);
        }
        let mut plan = CastPlan::default();
        let value = plan.convert(self, ty, pos)?;
        plan.commit(undo);
        Ok(value)
    }

    /// Convert all arguments as one boundary, including constraints on shared arrays.
    pub fn cast_many<'a>(
        values: &mut [Self],
        mut types: impl ExactSizeIterator<Item = &'a Type>,
        pos: Pos,
        undo: &mut ArrayConstraintUndo,
    ) -> Result<()> {
        assert_eq!(values.len(), types.len());
        // Leave the matching prefix untouched. Stage the remaining arguments
        // together so a later error cannot partially convert any of them.
        let Some((start, ty)) = types
            .by_ref()
            .enumerate()
            .find(|&(i, ty)| !values[i].cast_is_noop(ty))
        else {
            return Ok(());
        };
        let values = &mut values[start..];
        let types = std::iter::once(ty).chain(types);
        let mut plan = CastPlan::default();
        let converted = values
            .iter()
            .cloned()
            .zip(types)
            .map(|(value, ty)| plan.convert(value, ty, pos))
            .collect::<Result<Vec<_>>>()?;
        plan.commit(undo);
        for (slot, value) in values.iter_mut().zip(converted) {
            *slot = value;
        }
        Ok(())
    }

    fn number(&self, pos: Pos) -> Result<f64> {
        match self {
            Self::Int(n) => Ok(f64::from(*n)),
            Self::Number(n) => Ok(*n),
            Self::Long(_) => Err(pos.error("i64 and f64 require an explicit conversion")),
            Self::ULong(_) => Err(pos.error("u64 and f64 require an explicit conversion")),
            _ => Err(pos.error("expected a number")),
        }
    }

    pub fn convert_numeric(&self, ty: &Type, pos: Pos) -> Result<Self> {
        match (ty, self) {
            (Type::I32, Self::Int(n)) => Ok(Self::Int(*n)),
            (Type::I32, Self::Long(n)) => i32::try_from(*n)
                .map(Self::Int)
                .map_err(|_| pos.error("expected an in-range i32 integer")),
            (Type::I32, Self::Number(n)) if *n == f64::from(*n as i32) => Ok(Self::Int(*n as i32)),
            (Type::I32, Self::ULong(n)) => i32::try_from(*n)
                .map(Self::Int)
                .map_err(|_| pos.error("expected an in-range i32 integer")),
            (Type::I64, Self::Int(n)) => Ok(Self::Long(i64::from(*n))),
            (Type::I64, Self::Long(n)) => Ok(Self::Long(*n)),
            (Type::I64, Self::ULong(n)) => i64::try_from(*n)
                .map(Self::Long)
                .map_err(|_| pos.error("expected an in-range i64 integer")),
            (Type::U64, Self::Int(n)) => u64::try_from(*n)
                .map(Self::ULong)
                .map_err(|_| pos.error(U64_EXPECTED)),
            (Type::U64, Self::Long(n)) => u64::try_from(*n)
                .map(Self::ULong)
                .map_err(|_| pos.error(U64_EXPECTED)),
            (Type::U64, Self::ULong(n)) => Ok(Self::ULong(*n)),
            // Exact: every integer in [0, 2^64) that f64 holds converts.
            (Type::U64, Self::Number(n))
                if n.is_finite() && n.fract() == 0.0 && *n >= 0.0 && *n < 2.0_f64.powi(64) =>
            {
                Ok(Self::ULong(*n as u64))
            }
            (Type::I64, Self::Number(n))
                if n.is_finite()
                    && n.fract() == 0.0
                    && *n >= i64::MIN as f64
                    && *n < 2.0_f64.powi(63) =>
            {
                Ok(Self::Long(*n as i64))
            }
            (Type::Number, Self::Int(n)) => Ok(Self::Number(f64::from(*n))),
            (Type::Number, Self::Long(n)) => Ok(Self::Number(*n as f64)),
            (Type::Number, Self::ULong(n)) => Ok(Self::Number(*n as f64)),
            (Type::Number, Self::Number(n)) => Ok(Self::Number(*n)),
            (Type::I32, _) => Err(pos.error("expected an in-range i32 integer")),
            (Type::I64, _) => Err(pos.error("expected an in-range i64 integer")),
            (Type::U64, _) => Err(pos.error(U64_EXPECTED)),
            (Type::Number, _) => Err(pos.error("expected a number")),
            _ => unreachable!("numeric conversion target"),
        }
    }

    pub fn boolean(&self, pos: Pos) -> Result<bool> {
        match self {
            Self::Bool(b) => Ok(*b),
            _ => Err(pos.error("expected bool")),
        }
    }

    pub fn into_text(self) -> Self {
        match self {
            Self::Text(_) => self,
            _ => Self::Text(self.to_string().into()),
        }
    }

    pub(crate) fn array_elements(&self) -> Option<Ref<'_, [Value]>> {
        let Self::Array(array) = self else {
            return None;
        };
        Some(Ref::map(array.borrow(), |data| data.elements.as_slice()))
    }

    pub(crate) fn network_bytes(&self, limit: usize) -> std::io::Result<Vec<u8>> {
        use std::io::Error;
        let Self::Array(array) = self else {
            return Err(Error::other("expected a byte array"));
        };
        let data = array.borrow();
        if data.elements.len() > limit {
            return Err(Error::other("network payload too large"));
        }
        data.elements
            .iter()
            .map(|v| match v {
                Self::Int(b @ 0..=255) => Ok(*b as u8),
                _ => Err(Error::other("expected i32 bytes in 0..255")),
            })
            .collect()
    }

    pub(crate) fn text_array_prefix(&self, count: usize) -> Option<Vec<Rc<str>>> {
        let Self::Array(array) = self else {
            return None;
        };
        let data = array.borrow();
        data.elements
            .iter()
            .take(count)
            .map(|v| match v {
                Self::Text(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    // Check metadata only: admission may still fail because a different
    // borrower has exclusive access to this element.
    pub(crate) fn i32_array_len(&self) -> Option<usize> {
        let Self::Array(arr) = self else { return None };
        let data = arr.borrow();
        data.constraint
            .as_ref()
            .is_some_and(|c| c.element_type == Type::I32)
            .then_some(data.elements.len())
    }

    fn json_key<'a>(&self, idx: &'a Self) -> Option<&'a str> {
        match (self, idx) {
            (Self::Object(obj), Self::Text(key))
                if matches!(obj.borrow().layout, ObjectLayout::Json(_)) =>
            {
                Some(key)
            }
            _ => None,
        }
    }

    pub fn index(&self, idx: &Self, pos: Pos) -> Result<Self> {
        if let Some(key) = self.json_key(idx) {
            return self.property(key, pos);
        }
        match self {
            Self::Array(arr) => array_item(arr, idx, pos),
            Self::Text(s) => nonnegative_index(idx, "string index must be an integer", pos)?
                .and_then(|i| s.chars().nth(i))
                .map(|c| Self::Text(Rc::from(c.encode_utf8(&mut [0; 4]) as &str)))
                .ok_or_else(|| pos.error("index out of bounds")),
            _ => Err(pos.error("cannot index non-array")),
        }
    }

    fn index_assignment_target(&self, pos: Pos) -> Result<&ArrayRef> {
        match self {
            Self::Array(arr) => Ok(arr),
            Self::Text(_) => Err(pos.error("cannot assign to string index")),
            _ => Err(pos.error("cannot index non-array")),
        }
    }

    pub fn index_for_update(&self, idx: &Self, pos: Pos) -> Result<Self> {
        if let Some(key) = self.json_key(idx) {
            return self.property(key, pos);
        }
        array_item(self.index_assignment_target(pos)?, idx, pos)
    }

    pub fn set_index(
        &self,
        idx: &Self,
        val: Self,
        pos: Pos,
        undo: &mut ArrayConstraintUndo,
    ) -> Result<()> {
        if let Some(key) = self.json_key(idx) {
            return self.set_property(key, val, pos, undo);
        }
        let arr = self.index_assignment_target(pos)?;
        let i = checked_index(idx, arr.borrow().elements.len(), pos)?;
        let val =
            val.prepare_array_element(arr, "array assignment would create a cycle", pos, undo)?;
        arr.borrow_mut().elements[i] = val;
        Ok(())
    }

    fn prepare_array_element(
        self,
        arr: &ArrayRef,
        cycle_error: &str,
        pos: Pos,
        undo: &mut ArrayConstraintUndo,
    ) -> Result<Self> {
        if self.reaches_container(ContainerId::Array(Rc::as_ptr(arr))) {
            return Err(pos.error(cycle_error));
        }
        // Cycle checking above ensures the cast cannot touch the destination.
        match &arr.borrow().constraint {
            Some(constraint) => self.cast(&constraint.element_type, pos, undo),
            None => Ok(self),
        }
    }

    fn reaches_container(&self, target: ContainerId) -> bool {
        let Some(mut container) = ContainerRef::of(self) else {
            return false;
        };
        // Existing graphs are acyclic: no descendant can revisit the root.
        // Flat records and scalar arrays need no worklist or visited allocation.
        let mut visited = HashSet::new();
        let mut pending = Vec::new();
        loop {
            if container.id() == target {
                return true;
            }
            for child in container.children().iter().filter_map(ContainerRef::of) {
                if visited.insert(child.id()) {
                    pending.push(child);
                }
            }
            let Some(next) = pending.pop() else {
                return false;
            };
            container = next;
        }
    }

    fn missing_property(prop: &str, pos: Pos) -> crate::lexer::Error {
        pos.error(format!("property '{prop}' not found"))
    }

    fn read_field(object: &ObjectRef, prop: &str, pos: Pos) -> Result<Self> {
        let data = object.borrow();
        match data.fields().slot(prop) {
            Some(slot) => Ok(data.values[slot].clone()),
            None if !matches!(data.layout, ObjectLayout::Struct(_)) => Ok(Self::Null),
            None => Err(Self::missing_property(prop, pos)),
        }
    }

    // Only for slots linked to a checked nominal receiver. Derived layouts
    // preserve every slot of their parent prefix, including private ones.
    pub fn field_at(&self, slot: usize) -> Self {
        let Self::Object(object) = self else {
            unreachable!()
        };
        object.borrow().values[slot].clone()
    }

    pub fn property(&self, prop: &str, pos: Pos) -> Result<Self> {
        let len = match (self, prop) {
            (Self::Object(object), _) => return Self::read_field(object, prop, pos),
            (Self::Array(arr), "length") => arr.borrow().elements.len(),
            (Self::Text(s), "length") => s.chars().count(),
            _ => return Err(Self::missing_property(prop, pos)),
        };
        Self::length_value(len, pos)
    }

    fn property_assignment_target(&self, prop: &str, pos: Pos) -> Result<&ObjectRef> {
        match (self, prop) {
            (Self::Object(object), _) => Ok(object),
            (Self::Array(_) | Self::Text(_), "length") => {
                Err(pos.error("cannot assign to read-only property 'length'"))
            }
            _ => Err(Self::missing_property(prop, pos)),
        }
    }

    pub fn property_for_update(&self, prop: &str, pos: Pos) -> Result<Self> {
        Self::read_field(self.property_assignment_target(prop, pos)?, prop, pos)
    }

    pub fn set_property(
        &self,
        prop: &str,
        value: Self,
        pos: Pos,
        undo: &mut ArrayConstraintUndo,
    ) -> Result<()> {
        let object = self.property_assignment_target(prop, pos)?;
        let slot = object.borrow().fields().slot(prop);
        if let Some(slot) = slot {
            return self.set_field_at(slot, value, pos, undo);
        }
        if matches!(object.borrow().layout, ObjectLayout::Struct(_)) {
            return Err(Self::missing_property(prop, pos));
        }
        value.check_property_cycle(object, pos)?;
        let mut data = object.borrow_mut();
        let (ObjectLayout::Dynamic(fields) | ObjectLayout::Json(fields)) = &mut data.layout else {
            unreachable!()
        };
        fields.append(prop);
        data.values.push(value);
        Ok(())
    }

    fn check_property_cycle(&self, object: &ObjectRef, pos: Pos) -> Result<()> {
        if matches!(self, Self::Array(_) | Self::Object(_))
            && self.reaches_container(ContainerId::Object(Rc::as_ptr(object)))
        {
            return Err(pos.error("property assignment would create a cycle"));
        }
        Ok(())
    }

    pub fn set_field_at(
        &self,
        slot: usize,
        value: Self,
        pos: Pos,
        undo: &mut ArrayConstraintUndo,
    ) -> Result<()> {
        let Self::Object(object) = self else {
            unreachable!()
        };
        // No mutable borrow across graph traversal. After the cycle check,
        // converting this value cannot access the destination through an alias.
        value.check_property_cycle(object, pos)?;
        let mut data = object.borrow_mut();
        let value = match &data.layout {
            ObjectLayout::Struct(def) => value.cast(&def.types[slot], pos, undo)?,
            ObjectLayout::Dynamic(_) | ObjectLayout::Json(_) => value,
        };
        data.values[slot] = value;
        Ok(())
    }

    fn length_value(len: usize, pos: Pos) -> Result<Self> {
        i32::try_from(len)
            .map(Self::Int)
            .map_err(|_| pos.error("length out of range"))
    }

    pub fn struct_id(&self) -> Option<StructId> {
        if let Self::Object(obj) = self
            && let ObjectLayout::Struct(def) = &obj.borrow().layout
        {
            return Some(def.id);
        }
        None
    }

    pub fn call_method(
        &self,
        name: &str,
        mut args: Vec<Self>,
        pos: Pos,
        undo: &mut ArrayConstraintUndo,
    ) -> Result<Self> {
        let method = match BuiltinMethod::resolve(name, args.len(), pos)? {
            BuiltinMethod::Array(method) => method,
            BuiltinMethod::String(method) => {
                return self.call_string_method(name, method, &args, pos);
            }
        };
        let Self::Array(arr) = self else {
            return Err(pos.error(format!("method '{name}' requires an array")));
        };
        let (kind, len) = {
            let data = arr.borrow();
            (
                data.constraint.as_ref().map(|c| c.kind),
                data.elements.len(),
            )
        };
        match kind {
            Some(ArrayKind::Fixed(_)) => {
                return Err(pos.error(format!("cannot call '{name}' on a fixed-length array")));
            }
            None => {
                return Err(pos.error(format!("method '{name}' requires a dynamic array (T[])")));
            }
            Some(ArrayKind::Dynamic) => {}
        }
        match method {
            ArrayMethod::Push => {
                let new_len = len
                    .checked_add(1)
                    .ok_or_else(|| pos.error("length out of range"))?;
                let result = Self::length_value(new_len, pos)?;
                let val = args.pop().unwrap().prepare_array_element(
                    arr,
                    "array push would create a cycle",
                    pos,
                    undo,
                )?;
                arr.borrow_mut().elements.push(val);
                Ok(result)
            }
            ArrayMethod::Pop => arr
                .borrow_mut()
                .elements
                .pop()
                .ok_or_else(|| pos.error("cannot pop an empty array")),
        }
    }

    fn call_string_method(
        &self,
        name: &str,
        method: StringMethod,
        args: &[Self],
        pos: Pos,
    ) -> Result<Self> {
        let Self::Text(s) = self else {
            return Err(pos.error(format!("method '{name}' requires a string")));
        };
        match method {
            StringMethod::Slice => {
                let bounds_error = || pos.error("slice bounds out of range");
                let integer_error = "slice bounds must be integers";
                let start = nonnegative_index(&args[0], integer_error, pos)?;
                let end = nonnegative_index(&args[1], integer_error, pos)?;
                let (Some(start), Some(end)) = (start, end) else {
                    return Err(bounds_error());
                };
                if start > end {
                    return Err(bounds_error());
                }
                // Include the boundary immediately after the last scalar.
                let mut bytes = s.char_indices().map(|(byte, _)| byte).chain([s.len()]);
                let from = bytes.nth(start).ok_or_else(bounds_error)?;
                let to = if start == end {
                    from
                } else {
                    bytes.nth(end - start - 1).ok_or_else(bounds_error)?
                };
                Ok(Self::Text(s[from..to].into()))
            }
            StringMethod::IndexOf => {
                let Self::Text(sub) = &args[0] else {
                    return Err(pos.error("indexOf expects a string"));
                };
                let offset = s.find(sub.as_ref()).map(|byte| s[..byte].chars().count());
                match offset {
                    Some(i) => i32::try_from(i)
                        .map(Self::Int)
                        .map_err(|_| pos.error("string position out of range")),
                    None => Ok(Self::Int(-1)),
                }
            }
        }
    }

    pub fn unary(&self, op: &str, pos: Pos) -> Result<Self> {
        match (op, self) {
            ("!", v) => Ok(Self::Bool(!v.boolean(pos)?)),
            ("~", Self::Int(n)) => Ok(Self::Int(!n)),
            ("~", Self::Long(n)) => Ok(Self::Long(!n)),
            ("~", Self::ULong(n)) => Ok(Self::ULong(!n)),
            ("~", _) => Err(pos.error("bitwise operators require integer operands")),
            ("-", Self::Int(n)) => n
                .checked_neg()
                .map(Self::Int)
                .ok_or_else(|| pos.error("i32 overflow")),
            ("-", Self::Long(n)) => n
                .checked_neg()
                .map(Self::Long)
                .ok_or_else(|| pos.error("i64 overflow")),
            ("-", Self::ULong(0)) => Ok(Self::ULong(0)),
            ("-", Self::ULong(_)) => Err(pos.error("u64 underflow")),
            ("-", v) => Ok(Self::Number(-v.number(pos)?)),
            _ => Err(pos.error("unsupported unary operation")),
        }
    }

    pub fn strict_eq(&self, rhs: &Self) -> bool {
        match (self, rhs) {
            (Self::Int(i), Self::Long(n)) | (Self::Long(n), Self::Int(i)) => i64::from(*i) == *n,
            (Self::Int(i), Self::Number(n)) | (Self::Number(n), Self::Int(i)) => {
                f64::from(*i) == *n
            }
            _ => self == rhs,
        }
    }

    #[inline]
    pub fn binary(&self, op: BinaryOp, rhs: &Self, pos: Pos) -> Result<Self> {
        match (self, rhs) {
            (Self::Int(x), Self::Int(y)) => op.integers(*x, *y, pos),
            (Self::Long(x), Self::Long(y)) => op.long_integers(*x, *y, pos),
            (Self::Int(x), Self::Long(y)) => op.long_integers(i64::from(*x), *y, pos),
            (Self::Long(x), Self::Int(y)) => op.long_integers(*x, i64::from(*y), pos),
            (Self::ULong(x), Self::ULong(y)) => op.unsigned(*x, *y, pos),
            _ => self.dynamic_binary(op, rhs, pos),
        }
    }

    /// A binary operation where one operand may be a non-negative integer
    /// literal, which becomes a u64 next to a u64.
    pub(crate) fn binary_literal(
        &self,
        op: BinaryOp,
        rhs: &Self,
        literal: Literal,
        pos: Pos,
    ) -> Result<Self> {
        let adapt = |v: &Self| match v {
            Self::Int(n) => u64::try_from(*n).ok().map(Self::ULong),
            Self::Long(n) => u64::try_from(*n).ok().map(Self::ULong),
            _ => None,
        };
        match (literal, self, rhs) {
            (Literal::Right, Self::ULong(_), v) => {
                if let Some(v) = adapt(v) {
                    return self.binary(op, &v, pos);
                }
            }
            (Literal::Left, v, Self::ULong(_)) => {
                if let Some(v) = adapt(v) {
                    return v.binary(op, rhs, pos);
                }
            }
            _ => {}
        }
        self.binary(op, rhs, pos)
    }

    fn dynamic_binary(&self, op: BinaryOp, rhs: &Self, pos: Pos) -> Result<Self> {
        use BinaryOp::*;
        use Value::*;
        if matches!((self, rhs), (Long(_), Number(_)) | (Number(_), Long(_))) {
            return Err(pos.error("i64 and f64 require an explicit conversion"));
        }
        // A u64 mixes only with another u64 or an adjacent literal.
        let other = match (self, rhs) {
            (ULong(_), ULong(_)) => None,
            (ULong(_), v) | (v, ULong(_)) => Some(v),
            _ => None,
        };
        if let Some(v) = other {
            let name = match v {
                Int(_) => Some("i32"),
                Long(_) => Some("i64"),
                Number(_) => Some("f64"),
                _ => None,
            };
            if let Some(name) = name {
                return Err(pos.error(format!("u64 and {name} require an explicit conversion")));
            }
        }
        if matches!(op, Eq | Ne) {
            return Ok(Bool(self.strict_eq(rhs) == (op == Eq)));
        }
        if matches!(self, Object(_))
            && matches!(op, Add | Sub | Mul | Div | Rem | Lt | Le | Gt | Ge)
        {
            return Err(pos.error(RESTRICTED_ARITHMETIC));
        }
        if op == Add && (matches!(self, Text(_)) || matches!(rhs, Text(_))) {
            let (Text(a), Text(b)) = (self, rhs) else {
                return Err(
                    pos.error("string concatenation requires two strings; use String(value)")
                );
            };
            return Ok(Text(format!("{a}{b}").into()));
        }
        if matches!(op, And | Or | Xor | Shl | Shr | Ushr) {
            return Err(pos.error("bitwise operators require integer operands"));
        }
        let (x, y) = (self.number(pos)?, rhs.number(pos)?);
        Ok(match op {
            Add => Number(x + y),
            Sub => Number(x - y),
            Mul => Number(x * y),
            Div => Number(x / y),
            Rem => Number(x % y),
            Lt => Bool(x < y),
            Le => Bool(x <= y),
            Gt => Bool(x > y),
            Ge => Bool(x >= y),
            _ => unreachable!("equality and bitwise operations handled above"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POS: Pos = Pos { line: 1, col: 1 };
    const ZERO: Value = Value::Int(0);

    #[test]
    fn field_index_promotion_preserves_order_aliases_and_missing_fields() {
        let mut undo = ArrayConstraintUndo::default();
        let names: Vec<_> = (0..FieldNames::LINEAR_LIMIT + 2)
            .map(|i| format!("字段{i}"))
            .collect();
        let values = (0..names.len())
            .map(|i| Value::Int(i as i32))
            .collect::<Vec<_>>();
        let object = Value::object(Vec::new(), Vec::new());
        let alias = object.clone();
        for (i, name) in names.iter().enumerate() {
            assert_eq!(object.property(name, POS).unwrap(), Value::Null);
            object
                .set_property(name, values[i].clone(), POS, &mut undo)
                .unwrap();
            for j in 0..=i {
                assert_eq!(alias.property(&names[j], POS).unwrap(), values[j]);
            }
        }
        let full = Value::object(names.clone(), values);
        assert_eq!(full.to_string(), object.to_string());
        alias
            .set_property(&names[0], Value::Int(99), POS, &mut undo)
            .unwrap();
        assert_eq!(object.property(&names[0], POS).unwrap(), Value::Int(99));
        assert!(
            alias
                .set_property("self", object.clone(), POS, &mut undo)
                .is_err()
        );
        assert_eq!(object.property("self", POS).unwrap(), Value::Null);

        let def = StructDef::new(
            StructId(1),
            "Wide".into(),
            names.iter().map(|s| (s.clone(), Type::I32)).collect(),
        );
        for (i, name) in names.iter().enumerate() {
            assert_eq!(def.slot(name), Some(i));
        }
        assert_eq!(def.slot("other"), None);
    }

    #[test]
    fn deep_array_formats_and_drops_iteratively() {
        const DEPTH: usize = 100_000;
        let leaf = Rc::<str>::from("7");
        let weak_leaf = Rc::downgrade(&leaf);
        let mut value = Value::Text(leaf);
        for _ in 0..DEPTH {
            value = Value::array(vec![value]);
        }

        let output = value.to_string();
        let bytes = output.as_bytes();
        assert_eq!(bytes.len(), 2 * DEPTH + 1);
        assert!(bytes[..DEPTH].iter().all(|&byte| byte == b'['));
        assert_eq!(bytes[DEPTH], b'7');
        assert!(bytes[DEPTH + 1..].iter().all(|&byte| byte == b']'));

        drop(value);
        assert!(weak_leaf.upgrade().is_none());
    }

    fn node_def() -> Rc<StructDef> {
        let id = StructId(0);
        Rc::new(StructDef::new(
            id,
            "Node".into(),
            vec![(
                "children".into(),
                Type::DynArray(Box::new(Type::Struct(id))),
            )],
        ))
    }

    fn node(def: &Rc<StructDef>, children: Value) -> Value {
        Value::structure(
            Rc::clone(def),
            [(0, POS, children)].into_iter(),
            &mut ArrayConstraintUndo::default(),
        )
        .unwrap()
    }

    #[test]
    fn matching_casts_preserve_values_and_skip_dynamic_array_constraints() {
        let def = node_def();
        let array = Value::array(vec![Value::Number(3.0)]);
        let object = node(&def, Value::array(vec![]));
        let original = [
            array,
            Value::Null,
            Value::Int(1),
            Value::Number(-0.0),
            Value::Bool(true),
            Value::Text("text".into()),
            object,
        ];
        let types = [
            Type::Dynamic,
            Type::Dynamic,
            Type::I32,
            Type::Number,
            Type::Bool,
            Type::String,
            Type::Struct(def.id),
        ];
        let mut undo = ArrayConstraintUndo::new(1);
        let mut values = original.clone();
        Value::cast_many(&mut values, types.iter(), POS, &mut undo).unwrap();
        assert_eq!(values, original);
        assert!(matches!(values[3], Value::Number(n) if n.is_sign_negative()));
        let Value::Array(array) = &values[0] else {
            unreachable!()
        };
        assert!(array.borrow().constraint.is_none());
        for (value, ty) in values.into_iter().zip(&types) {
            assert_eq!(value.clone().cast(ty, POS, &mut undo).unwrap(), value);
        }
        assert!(undo.entries.is_empty());

        let other = Type::Struct(StructId(def.id.0 + 1));
        let error = original[6]
            .clone()
            .cast(&other, POS, &mut undo)
            .unwrap_err();
        assert_eq!(error.message, "expected matching struct type");
    }

    #[test]
    fn cast_many_stages_conversions_across_shared_arguments() {
        let array = Value::array(vec![Value::Number(3.0)]);
        let mut values = [
            Value::Bool(true),
            Value::Int(2),
            array.clone(),
            array.clone(),
        ];
        let integers = Type::DynArray(Box::new(Type::I32));
        let mut types = [
            Type::Bool,
            Type::Number,
            integers.clone(),
            Type::DynArray(Box::new(Type::Number)),
        ];
        let mut undo = ArrayConstraintUndo::new(1);
        let error = Value::cast_many(&mut values, types.iter(), POS, &mut undo).unwrap_err();
        assert_eq!(
            error.message,
            "incompatible array element type: already I32, requested Number"
        );
        assert_eq!(
            values,
            [
                Value::Bool(true),
                Value::Int(2),
                array.clone(),
                array.clone()
            ]
        );
        assert_eq!(array.index(&ZERO, POS).unwrap(), Value::Number(3.0));
        assert!(undo.entries.is_empty());

        types[3] = integers;
        Value::cast_many(&mut values, types.iter(), POS, &mut undo).unwrap();
        assert_eq!(
            values,
            [
                Value::Bool(true),
                Value::Number(2.0),
                array.clone(),
                array.clone()
            ]
        );
        assert_eq!(array.index(&ZERO, POS).unwrap(), Value::Int(3));
        assert_eq!(undo.entries.len(), 1);
        let Value::Array(data) = &array else {
            unreachable!()
        };
        assert!(data.borrow().constraint.is_some());
        undo.restore([(&array, &Type::Dynamic)].into_iter());
        assert!(data.borrow().constraint.is_none());
        assert_eq!(array.index(&ZERO, POS).unwrap(), Value::Int(3));
    }

    #[test]
    fn structure_keeps_array_casts_atomic_after_plan_promotion() {
        let integers = Type::DynArray(Box::new(Type::I32));
        let numbers = Type::DynArray(Box::new(Type::Number));
        let def = Rc::new(StructDef::new(
            StructId(0),
            "Record".into(),
            vec![
                ("conflict".into(), numbers),
                ("other".into(), integers.clone()),
                ("first".into(), integers),
                ("flag".into(), Type::Bool),
            ],
        ));
        let first = Value::array(vec![Value::Number(3.0)]);
        let other = Value::array(vec![Value::Number(4.0)]);
        let mut undo = ArrayConstraintUndo::new(1);
        let fields = || {
            [
                (3, POS, Value::Bool(true)),
                (2, POS, first.clone()),
                (1, POS, other.clone()),
            ]
            .into_iter()
        };
        let error = Value::structure(
            Rc::clone(&def),
            fields().chain([(0, POS, first.clone())]),
            &mut undo,
        )
        .unwrap_err();
        assert_eq!(
            error.message,
            "incompatible array element type: already I32, requested Number"
        );
        assert_eq!(first.index(&ZERO, POS).unwrap(), Value::Number(3.0));
        assert_eq!(other.index(&ZERO, POS).unwrap(), Value::Number(4.0));
        for value in [&first, &other] {
            let Value::Array(data) = value else {
                unreachable!()
            };
            assert!(data.borrow().constraint.is_none());
        }
        assert!(undo.entries.is_empty());
        let extra = Value::array(vec![Value::Number(5.0)]);
        let record = Value::structure(def, fields().chain([(0, POS, extra)]), &mut undo).unwrap();
        assert_eq!(record.property("first", POS).unwrap(), first);
        assert_eq!(record.property("other", POS).unwrap(), other);
        assert_eq!(first.index(&ZERO, POS).unwrap(), Value::Int(3));
        assert_eq!(other.index(&ZERO, POS).unwrap(), Value::Int(4));
        assert_eq!(undo.entries.len(), 3);
    }

    #[test]
    fn deep_mixed_graph_formats_and_drops_iteratively() {
        const DEPTH: usize = 50_000; // A struct and an array at each level.
        let def = node_def();
        let mut value = node(&def, Value::array(vec![]));
        let Value::Object(leaf) = &value else {
            unreachable!()
        };
        let weak_leaf = Rc::downgrade(leaf);
        for _ in 0..DEPTH {
            value = node(&def, Value::array(vec![value]));
        }
        let output = value.to_string();
        let prefix = "Node {children: [";
        let inner = "Node {children: []}";
        let (opens, rest) = output.split_at(prefix.len() * DEPTH);
        let (middle, closes) = rest.split_at(inner.len());
        assert_eq!(opens, prefix.repeat(DEPTH));
        assert_eq!(middle, inner);
        assert_eq!(closes, "]}".repeat(DEPTH));
        drop(value);
        assert!(weak_leaf.upgrade().is_none());
        assert_eq!(Rc::strong_count(&def), 1);
    }

    #[test]
    fn rollback_follows_deep_roots_and_revisits_arrays_reached_through_typed_edges() {
        let row = Value::array(vec![]);
        let rows = Value::array(vec![row.clone()]);
        let def = Rc::new(StructDef::new(
            StructId(0),
            "Holder".into(),
            vec![(
                "rows".into(),
                Type::DynArray(Box::new(Type::DynArray(Box::new(Type::I32)))),
            )],
        ));
        let mut undo = ArrayConstraintUndo::new(1);
        let mut root =
            Value::structure(def, [(0, POS, rows.clone())].into_iter(), &mut undo).unwrap();
        for _ in 0..100_000 {
            root = undo.array(vec![root]);
        }
        // The worklist visits `rows` through the untyped root first, then
        // through the struct field. Its row must inherit the kept constraint.
        undo.restore([(&root, &Type::Dynamic), (&rows, &Type::Dynamic)].into_iter());
        assert_eq!(
            row.call_method(
                "push",
                vec![Value::Int(1)],
                POS,
                &mut ArrayConstraintUndo::default(),
            )
            .unwrap(),
            Value::Int(1)
        );
    }

    #[test]
    fn mixed_struct_array_writes_reject_cycles_without_mutation() {
        let def = node_def();
        let leaf = node(&def, Value::array(vec![]));
        let children = Value::array(vec![leaf.clone()]);
        let root = node(&def, children.clone());
        let mut undo = ArrayConstraintUndo::default();
        let error = children
            .set_index(&ZERO, root.clone(), POS, &mut undo)
            .unwrap_err();
        assert_eq!(error.message, "array assignment would create a cycle");
        assert_eq!(children.index(&ZERO, POS).unwrap(), leaf);
        let error = children
            .call_method("push", vec![root.clone()], POS, &mut undo)
            .unwrap_err();
        assert_eq!(error.message, "array push would create a cycle");
        assert_eq!(children.property("length", POS).unwrap(), Value::Int(1));

        let rhs = Value::array(vec![root.clone()]);
        let error = root
            .set_property("children", rhs.clone(), POS, &mut undo)
            .unwrap_err();
        assert_eq!(error.message, "property assignment would create a cycle");
        assert_eq!(root.property("children", POS).unwrap(), children);
        // The failed write must not constrain the RHS array either.
        rhs.set_index(&ZERO, Value::Bool(true), POS, &mut undo)
            .unwrap();
        assert_eq!(rhs.index(&ZERO, POS).unwrap(), Value::Bool(true));
    }

    #[test]
    fn array_format_and_drop_preserve_shared_children() {
        let leaf = Value::array(vec![Value::Int(2), Value::Int(3)]);
        let Value::Array(array_ref) = &leaf else {
            unreachable!();
        };
        let weak_leaf = Rc::downgrade(array_ref);
        let normal = Value::array(vec![Value::Int(1), leaf.clone(), Value::Int(4)]);
        assert_eq!(normal.to_string(), "[1, [2, 3], 4]");
        drop(normal);
        assert_eq!(leaf.to_string(), "[2, 3]");

        let shared = Value::array(vec![leaf.clone(), leaf]);
        assert_eq!(shared.to_string(), "[[2, 3], [2, 3]]");
        drop(shared);
        assert!(weak_leaf.upgrade().is_none());
    }

    #[test]
    fn push_returns_i32_length_and_stores_the_cast_value() {
        let mut undo = ArrayConstraintUndo::default();
        let array = Value::array(vec![])
            .cast(&Type::DynArray(Box::new(Type::I32)), POS, &mut undo)
            .unwrap();
        assert_eq!(
            array
                .call_method("push", vec![Value::Number(7.0)], POS, &mut undo)
                .unwrap(),
            Value::Int(1),
        );
        assert_eq!(
            array.call_method("pop", vec![], POS, &mut undo).unwrap(),
            Value::Int(7),
        );
    }

    #[test]
    fn set_index_rejects_direct_cycle_without_mutation() {
        let target = Value::array(vec![Value::Int(7)]);
        let err = target
            .set_index(
                &ZERO,
                target.clone(),
                POS,
                &mut ArrayConstraintUndo::default(),
            )
            .unwrap_err();
        assert_eq!(err.message, "array assignment would create a cycle");
        assert_eq!(target.index(&ZERO, POS).unwrap(), Value::Int(7));
    }

    #[test]
    fn set_index_rejects_indirect_cycle_without_mutation() {
        let target = Value::array(vec![Value::Int(7)]);
        let inner = Value::array(vec![target.clone()]);
        let outer = Value::array(vec![inner]);
        let err = target
            .set_index(&ZERO, outer, POS, &mut ArrayConstraintUndo::default())
            .unwrap_err();
        assert_eq!(err.message, "array assignment would create a cycle");
        assert_eq!(target.index(&ZERO, POS).unwrap(), Value::Int(7));
    }

    #[test]
    fn set_index_accepts_shared_acyclic_arrays() {
        let leaf = Value::array(vec![Value::Int(7)]);
        let target = Value::array(vec![Value::Null, leaf.clone()]);
        let shared = Value::array(vec![leaf.clone(), leaf.clone()]);
        let mut undo = ArrayConstraintUndo::default();
        target
            .set_index(&ZERO, shared.clone(), POS, &mut undo)
            .unwrap();
        assert_eq!(target.index(&ZERO, POS).unwrap(), shared);
        leaf.set_index(&ZERO, Value::Int(8), POS, &mut undo)
            .unwrap();
        for index in [ZERO, Value::Int(1)] {
            let alias = shared.index(&index, POS).unwrap();
            assert_eq!(alias.index(&ZERO, POS).unwrap(), Value::Int(8));
        }
    }
}

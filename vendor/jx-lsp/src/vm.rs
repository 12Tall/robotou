//! Stack bytecode for the interpreter. JX calls use explicit frames, not the Rust call stack.
mod cleanup;
mod coroutines;
mod dispatch;
pub(crate) mod loan;
mod mistakes;
mod named;
use crate::inheritance::{self, Classes};
use crate::lexer::{Pos, Result};
use crate::module::{Module, ModuleError, ModuleGraph, ModuleResult};
use crate::scope::Scope;
use crate::stdlib::Builtin;
use crate::syntax::{
    CallArgs, CollectionFamily, Expr, Expression, Param, Pattern, PatternKind, PatternRead,
    Program, RecordKind, Statement, Stmt, SwitchArm, TypeRef,
};
use crate::value::{
    ArrayConstraintUndo, BinaryOp, Cursor, Literal, StructDef, StructId, Type, Value,
};
use dispatch::MethodSite;
pub(crate) use mistakes::{Mistake, tidy};
use named::{NamedArgs, NamedStack};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;

type Structs = HashMap<String, Rc<StructDef>>;

fn resolve_type(
    ty: &mut TypeRef,
    pos: Pos,
    lookup: &impl Fn(&str) -> Option<StructId>,
) -> Result<()> {
    match ty {
        Type::Named(name) => {
            *ty = Type::Struct(
                lookup(name).ok_or_else(|| pos.error(format!("unknown type '{name}'")))?,
            );
        }
        Type::Array(element, _) | Type::DynArray(element) => resolve_type(element, pos, lookup)?,
        _ => {}
    }
    Ok(())
}

// Assign IDs to all declarations before resolving their fields. Keep the new
// definitions separate until this submission has passed name resolution.
fn collect_structs(
    program: &[Stmt],
    existing: &Structs,
    base: usize,
    parents: &HashMap<String, crate::syntax::Parent>,
    implements: &HashMap<String, Vec<(String, Pos)>>,
) -> Result<Structs> {
    let mut ids = HashMap::new();
    let mut declarations = Vec::new();
    for stmt in program {
        if let Statement::StructDecl(name, fields, kind) = &stmt.kind {
            let id = StructId(base + declarations.len());
            if existing.contains_key(name) || ids.insert(name.as_str(), id).is_some() {
                return Err(stmt.kind.duplicate_name(name, stmt.pos));
            }
            declarations.push((name, fields, stmt.pos, kind));
        }
    }
    let mut defs = Vec::new();
    for (name, fields, _, kind) in &declarations {
        let fields = fields
            .iter()
            .map(|field| {
                let mut ty = field.ty.clone();
                resolve_type(&mut ty, field.pos, &|name| {
                    ids.get(name)
                        .copied()
                        .or_else(|| existing.get(name).map(|def| def.id))
                })?;
                Ok((field.name.clone(), ty))
            })
            .collect::<Result<_>>()?;
        let mut def = StructDef::new(ids[name.as_str()], (*name).clone(), fields);
        def.is_interface = **kind == crate::syntax::RecordDecl::Interface;
        def.is_class = **kind == crate::syntax::RecordDecl::Class;
        // Keep the immediate class first for super; interface IDs are cast
        // targets only. Imported definitions include private ancestors.
        let mut interfaces = Vec::new();
        let mut current = name.as_str();
        loop {
            for (interface, pos) in implements.get(current).into_iter().flatten() {
                let id = ids
                    .get(interface.as_str())
                    .copied()
                    .or_else(|| existing.get(interface).map(|def| def.id))
                    .ok_or_else(|| pos.error(format!("unknown interface '{interface}'")))?;
                interfaces.push(id);
            }
            let Some(parent) = parents.get(current) else {
                break;
            };
            if let Some(foreign) = existing.get(&parent.name) {
                def.ancestors.push(foreign.id);
                def.ancestors.extend_from_slice(&foreign.ancestors);
                break;
            }
            def.ancestors.push(ids[parent.name.as_str()]);
            current = &parent.name;
        }
        def.ancestors.extend(interfaces);
        defs.push(def);
    }

    // A directly required struct, including one inside a nonempty fixed array,
    // must be constructible first. Dynamic and empty arrays break the dependency.
    let mut required = vec![0; defs.len()];
    let mut dependents = vec![Vec::new(); defs.len()];
    for (i, def) in defs.iter().enumerate() {
        for mut ty in def.field_types() {
            while let Type::Array(element, len) = ty {
                if *len == 0 {
                    break;
                }
                ty = element;
            }
            if let Type::Struct(StructId(id)) = ty
                && *id >= base
            {
                required[i] += 1;
                dependents[id - base].push(i);
            }
        }
    }
    let mut ready: Vec<_> = (0..defs.len()).filter(|&i| required[i] == 0).collect();
    while let Some(i) = ready.pop() {
        for &parent in &dependents[i] {
            required[parent] -= 1;
            if required[parent] == 0 {
                ready.push(parent);
            }
        }
    }
    if let Some(i) = required.iter().position(|&count| count != 0) {
        let (name, _, pos, kind) = declarations[i];
        return Err(pos.error(format!(
            "{} '{name}' has a required field cycle",
            kind.keyword()
        )));
    }
    Ok(defs
        .into_iter()
        .map(|def| (def.name.clone(), Rc::new(def)))
        .collect())
}

struct Resolver<'a> {
    existing: &'a Structs,
    pending: &'a Structs,
}

impl Resolver<'_> {
    fn lookup(&self, name: &str) -> Option<&Rc<StructDef>> {
        self.pending.get(name).or_else(|| self.existing.get(name))
    }

    fn ty(&self, ty: &mut TypeRef, pos: Pos) -> Result<()> {
        resolve_type(ty, pos, &|name| self.lookup(name).map(|def| def.id))
    }

    fn expr(&self, expr: &mut Expr) -> Result<()> {
        match &mut expr.kind {
            Expression::Literal(_) | Expression::Name(_) => {}
            Expression::Unary(_, operand) | Expression::Property(operand, _) => {
                self.expr(operand)?
            }
            Expression::ShortCircuit(_, lhs, rhs)
            | Expression::Binary(_, lhs, rhs)
            | Expression::Index(lhs, rhs) => {
                self.expr(lhs)?;
                self.expr(rhs)?;
            }
            Expression::Choose(test, yes, no) => {
                self.expr(test)?;
                self.expr(yes)?;
                self.expr(no)?;
            }
            Expression::Call(_, args) => self.exprs(&mut args.values)?,
            Expression::Spread(_, args) | Expression::Array(args) | Expression::Template(args) => {
                self.exprs(args)?
            }
            Expression::MethodCall { args, .. } | Expression::Arithmetic(_, args) => {
                self.exprs(&mut args.values)?
            }
            Expression::Record(kind, fields) => {
                if let RecordKind::Named(name) = kind {
                    let def = self
                        .lookup(name)
                        .ok_or_else(|| expr.pos.error(format!("unknown struct '{name}'")))?;
                    if def.is_interface {
                        return Err(expr
                            .pos
                            .error(format!("cannot construct interface '{name}'")));
                    }
                    crate::syntax::check_fields(def, name, fields, expr.pos)?;
                    *kind = RecordKind::Struct(Rc::clone(def));
                }
                for field in fields {
                    self.expr(&mut field.value)?;
                }
            }
        }
        Ok(())
    }

    fn exprs(&self, exprs: &mut [Expr]) -> Result<()> {
        for expr in exprs {
            self.expr(expr)?;
        }
        Ok(())
    }

    fn statements(&self, body: &mut [Stmt]) -> Result<()> {
        for stmt in body {
            self.statement(stmt)?;
        }
        Ok(())
    }

    fn statement(&self, stmt: &mut Stmt) -> Result<()> {
        match &mut stmt.kind {
            Statement::StructDecl(..) | Statement::Break | Statement::Continue => {}
            Statement::Define(param, _, expr) => {
                self.ty(&mut param.ty, stmt.pos)?;
                self.expr(expr)?;
            }
            Statement::DefinePattern(pattern, _, expr) => {
                self.expr(expr)?;
                for default in pattern.defaults_mut() {
                    self.expr(default)?;
                }
            }
            Statement::Assign(_, expr)
            | Statement::Return(expr)
            | Statement::Throw(expr)
            | Statement::Defer { call: expr, .. }
            | Statement::Evaluate(expr) => self.expr(expr)?,
            Statement::Print(args) => self.exprs(args)?,
            Statement::AssignIndex {
                target, index, rhs, ..
            } => {
                self.expr(target)?;
                self.expr(index)?;
                self.expr(rhs)?;
            }
            Statement::AssignProperty { target, rhs, .. } => {
                self.expr(target)?;
                self.expr(rhs)?;
            }
            Statement::Function(_, params, result, body) => {
                for param in params {
                    self.ty(&mut param.ty, param.pos)?;
                    if let Some(pattern) = &mut param.pattern {
                        for default in pattern.defaults_mut() {
                            self.expr(default)?;
                        }
                    }
                    if let Some(default) = &mut param.default {
                        self.expr(default)?;
                    }
                }
                self.ty(result, stmt.pos)?;
                self.statements(body)?;
            }
            Statement::Block(body) => self.statements(body)?,
            Statement::Try(a, b) => {
                self.statements(a)?;
                self.statements(b)?;
            }
            Statement::If(test, yes, no) => {
                self.expr(test)?;
                self.statements(yes)?;
                self.statements(no)?;
            }
            Statement::While(test, body) => {
                self.expr(test)?;
                self.statements(body)?;
            }
            Statement::DoWhile(test, body) => {
                self.statements(body)?;
                self.expr(test)?;
            }
            Statement::Switch(value, arms) => {
                self.expr(value)?;
                for arm in arms {
                    if let Some(test) = &mut arm.test {
                        self.expr(test)?;
                    }
                    self.statements(&mut arm.body)?;
                }
            }
            Statement::ForIn {
                source, end, body, ..
            } => {
                self.expr(source)?;
                if let Some(end) = end {
                    self.expr(end)?;
                }
                self.statements(body)?;
            }
            Statement::For {
                init,
                test,
                step,
                body,
            } => {
                if let Some(init) = init {
                    self.statement(init)?;
                }
                self.expr(test)?;
                if let Some(step) = step {
                    self.statement(step)?;
                }
                self.statements(body)?;
            }
        }
        Ok(())
    }
}

// A REPL function can outlive the submission that compiled it. A global
// resolved later is only covered by a guard for the same declaration.
struct ReadSite {
    name: String,
    data_id: Option<(usize, Builtin)>,
    warned: Cell<bool>,
}

impl ReadSite {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            data_id: None,
            warned: Cell::new(false),
        }
    }

    fn check(&self, value: &Value, source: &str, pos: Pos, operation: &str) -> Result<()> {
        let name = &self.name;
        if matches!(value, Value::Null) {
            return Err(pos.error(format!(
                "unchecked result '{name}' after {operation} failed"
            )));
        }
        if !self.warned.replace(true) {
            eprintln!("{source}:{pos}: warning: unchecked result '{name}' from {operation}");
        }
        Ok(())
    }
}

enum Op {
    Push(Value),
    UncheckedResult(ReadSite, &'static str),
    Local(usize),
    Global(ReadSite),
    GlobalSlot(usize, usize),
    DefineGlobal(usize),
    SetGlobal(String),
    SetGlobalSlot(usize),
    SetLocal(usize, Type),
    Cast(Type),
    Unary(&'static str),
    LocalUnary(usize, &'static str),
    Binary(BinaryOp, Literal, Option<Box<MethodSite>>),
    OrderCall(BinaryOp, Literal, Box<MethodSite>),
    OrderResult(BinaryOp),
    LocalBinaryInt(usize, BinaryOp, i32, Option<Box<MethodSite>>),
    LocalBinaryLocal(usize, BinaryOp, usize, Option<Box<MethodSite>>),
    JumpUnless(usize),
    JumpUnlessLocalInt(usize, BinaryOp, i32, usize),
    JumpUnlessLocalLocal(usize, BinaryOp, usize, usize),
    JumpCase(usize, Literal),
    // Discard the saved assignment address only on the skipped path.
    SkipStore {
        op: &'static str,
        saved: usize,
        target: usize,
    },
    // On a short circuit keep the original operand as the result. The
    // optional suffix consumes it as its first operand on the other path.
    JumpNullish {
        optional: bool,
        target: usize,
    },
    // Choose between two readings of a literal RHS before evaluating it.
    JumpUnlessU64(Box<Place>, usize),
    Jump(usize),
    Protect(usize),
    Throw,
    IterStart {
        range: bool,
    },
    IterNext {
        indexed: bool,
        exit: usize,
    },
    EndIter,
    Truncate(usize),
    Discard,
    Print(usize),
    Defer {
        argc: usize,
        on_error: bool,
        action: Rc<Code>,
    },
    EnterGroup(bool), // fast failure
    Leave(usize),
    Fail(String),
    ToText,
    JoinText(usize),
    MakeArray(usize),
    // Elements written as non-negative literals become u64 when a sibling
    // of the new array is a u64.
    AdaptArray(Box<[usize]>),
    ArrayPart(bool),
    ObjectPart(Option<String>),
    MakeStruct(Rc<StructDef>, Vec<(usize, Pos)>),
    MakeObject(Vec<String>),
    PatternCheck(PatternKind),
    PatternRead {
        offset: usize,
        reads: Rc<[PatternRead]>,
        step: usize,
        missing: usize,
    },
    PatternFinish(usize, Vec<usize>),
    Index,
    LoanScalar,
    LoanIndex,
    LoanRange,
    LoanOffset,
    LoanCompare {
        kind: loan::Kind,
        message: Rc<str>,
    },
    ReadIndexForUpdate,
    Property(String),
    LocalProperty(usize, String),
    LocalField(usize, usize),
    AssignLocalField(usize, usize),
    ReadPropertyForUpdate(String),
    AssignProperty(String),
    AssignIndex,
    MethodCall(Box<MethodSite>),
    Call(Box<CallSite>),
    Builtin(Builtin, usize, bool), // function, argument count, has labels
    DeferOptional(usize),          // move supplied optional arguments past pattern locals
    Default(usize, usize),         // parameter slot, jump past its initializer
    Source(usize),                 // diagnostic module of an inherited default expression
    Return(usize),
}

// A write target whose declared type is only known when it runs.
enum Place {
    Global(String),
    GlobalSlot(usize),
    Index,            // [array, index] on the stack
    Push,             // [array] on the stack
    Property(String), // [object] on the stack
    Known(bool),      // resolved while compiling: is it a u64?
}

// Keep the alias for diagnostics even when the defining function is known.
// Calls occupy just one pointer in the instruction stream.
struct CallSite {
    spread: bool,
    name: String,
    argc: usize,
    named: Option<Box<NamedArgs>>,
    tail: bool,
    target: Option<(usize, usize)>, // defining module, function slot
    // Positional arguments that are non-negative integer literals: they
    // become u64 for a u64 parameter, even when the callee is found late.
    literals: u64,
}

impl CallSite {
    fn literals(args: &[Expr]) -> u64 {
        let mut bits = 0;
        for (i, arg) in args.iter().take(64).enumerate() {
            if literal_side(None, Some(arg)) == Literal::Right {
                bits |= 1 << i;
            }
        }
        bits
    }

    /// Check the arguments of `String` or a numeric conversion.
    fn conversion(&self, name: &str, pos: Pos) -> Result<()> {
        if self.named.is_some() {
            return Err(pos.error(format!("{name} does not accept named arguments")));
        }
        if self.argc != 1 {
            return Err(pos.error(format!("{name} expects one argument")));
        }
        Ok(())
    }

    /// Turn literal arguments into u64 where the parameter is a u64.
    fn adapt<'a>(&self, values: &mut [Value], params: impl Iterator<Item = (usize, &'a Type)>) {
        if self.literals == 0 {
            return;
        }
        for ((source, ty), value) in params.zip(values) {
            let wide = matches!(ty, Type::U64)
                || matches!(ty, Type::Nullable(inner) if **inner == Type::U64);
            if wide && source < 64 && self.literals & (1 << source) != 0 {
                let n = match value {
                    Value::Int(n) => u64::try_from(*n).ok(),
                    Value::Long(n) => u64::try_from(*n).ok(),
                    _ => None,
                };
                if let Some(n) = n {
                    *value = Value::ULong(n);
                }
            }
        }
    }
}

type Code = Vec<(Pos, Op)>;

struct Control {
    slots: usize,
    pending: usize,
    breaks: Vec<usize>,
    continues: Option<Vec<usize>>, // Only loops accept continue.
}

enum LoopTest<'a> {
    Before(&'a Expr),
    After(&'a Expr),
}

type FunctionTypes = HashMap<String, Vec<(String, Type)>>;

struct Compiler<'a> {
    code: Code,
    controls: Vec<Control>,
    pending: usize,
    imports: &'a Imports,
    functions: &'a FunctionTypes,
    layouts: &'a HashMap<StructId, &'a StructDef>,
    super_class: Option<StructId>,
    result: Type,
}

impl Compiler<'_> {
    fn new<'a>(
        imports: &'a Imports,
        functions: &'a FunctionTypes,
        layouts: &'a HashMap<StructId, &'a StructDef>,
    ) -> Compiler<'a> {
        Compiler {
            code: Vec::new(),
            controls: Vec::new(),
            pending: 0,
            imports,
            functions,
            layouts,
            super_class: None,
            result: Type::Dynamic,
        }
    }

    fn contextual_expr(expr: &Expr, expected: &Type) -> Expr {
        let mut expr = expr.clone();
        match expected {
            Type::I64 => Self::promote_i64_literals(&mut expr),
            Type::U64 => Self::promote_u64_literals(&mut expr),
            Type::Array(elem, _) | Type::DynArray(elem) => match &mut expr.kind {
                Expression::Array(values) => {
                    for value in values {
                        *value = Self::contextual_expr(value, elem);
                    }
                }
                Expression::Spread(crate::syntax::SpreadKind::Array(flags), values) => {
                    for (&spread, value) in flags.iter().zip(values) {
                        if !spread {
                            *value = Self::contextual_expr(value, elem);
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
        expr
    }

    fn promote_i64_literals(expr: &mut Expr) {
        match &mut expr.kind {
            Expression::Literal(Value::Int(n)) => {
                expr.kind = Expression::Literal(Value::Long(i64::from(*n)))
            }
            Expression::Unary(_, value) => Self::promote_i64_literals(value),
            Expression::Binary(_, left, right) | Expression::Choose(_, left, right) => {
                Self::promote_i64_literals(left);
                Self::promote_i64_literals(right);
            }
            Expression::Arithmetic(_, args) => {
                for value in &mut args.values {
                    Self::promote_i64_literals(value);
                }
            }
            _ => {}
        }
    }

    // Non-negative literals of a u64 context are u64. A negative literal
    // stays signed and fails at the boundary or in the operation.
    fn promote_u64_literals(expr: &mut Expr) {
        match &mut expr.kind {
            Expression::Literal(Value::Int(n)) if *n >= 0 => {
                expr.kind = Expression::Literal(Value::ULong(*n as u64))
            }
            Expression::Literal(Value::Long(n)) if *n >= 0 => {
                expr.kind = Expression::Literal(Value::ULong(*n as u64))
            }
            Expression::Binary(_, left, right) | Expression::Choose(_, left, right) => {
                Self::promote_u64_literals(left);
                Self::promote_u64_literals(right);
            }
            Expression::Arithmetic(_, args) => {
                for value in &mut args.values {
                    Self::promote_u64_literals(value);
                }
            }
            _ => {}
        }
    }

    fn u64_expr(expr: &Expr) -> Expr {
        let mut expr = expr.clone();
        match &mut expr.kind {
            Expression::Array(values) => {
                for value in values {
                    *value = Self::u64_expr(value);
                }
            }
            Expression::Spread(crate::syntax::SpreadKind::Array(flags), values) => {
                for (&spread, value) in flags.iter().zip(values) {
                    if !spread {
                        *value = Self::u64_expr(value);
                    }
                }
            }
            _ => Self::promote_u64_literals(&mut expr),
        }
        expr
    }

    // The value of a write. Literals become u64 when the target is one.
    fn stored(&mut self, scope: &Scope, rhs: &Expr, place: Option<Place>) {
        let Some(place) = place.filter(|_| crate::unsigned::adapts(rhs)) else {
            return self.expr(scope, rhs, false);
        };
        if let Place::Known(wide) = place {
            return if wide {
                self.expr(scope, &Self::u64_expr(rhs), false);
            } else {
                self.expr(scope, rhs, false);
            };
        }
        let other = self.emit(rhs.pos, Op::JumpUnlessU64(Box::new(place), 0));
        self.expr(scope, &Self::u64_expr(rhs), false);
        let end = self.emit(rhs.pos, Op::Jump(0));
        self.patch(other);
        self.expr(scope, rhs, false);
        self.patch(end);
    }

    fn expr_contextual(&mut self, scope: &Scope, expr: &Expr, expected: &Type, tail: bool) {
        let expr = Self::contextual_expr(expr, expected);
        self.expr(scope, &expr, tail);
        if matches!(
            expected,
            Type::Struct(_) | Type::Array(..) | Type::DynArray(_)
        ) && let Expression::MethodCall { method, .. } = &expr.kind
            && method == "parse"
            && let Some((_, Op::MethodCall(site))) = self.code.last_mut()
        {
            site.json_target = Some(Box::new(expected.clone()));
        }
    }

    fn emit(&mut self, pos: Pos, op: Op) -> usize {
        let at = self.code.len();
        self.code.push((pos, op));
        at
    }

    fn patch(&mut self, at: usize) {
        let end = self.code.len();
        match &mut self.code[at].1 {
            Op::JumpUnless(target)
            | Op::PatternRead {
                missing: target, ..
            }
            | Op::IterNext { exit: target, .. }
            | Op::Default(_, target)
            | Op::JumpUnlessLocalInt(.., target)
            | Op::JumpUnlessLocalLocal(.., target)
            | Op::SkipStore { target, .. }
            | Op::JumpNullish { target, .. }
            | Op::JumpCase(target, _)
            | Op::JumpUnlessU64(_, target)
            | Op::Protect(target)
            | Op::Jump(target) => *target = end,
            _ => unreachable!("not a jump"),
        }
    }

    fn update_store(
        &mut self,
        scope: &Scope,
        rhs: &Expr,
        update: Option<(&'static str, Pos)>,
        saved: usize,
        pos: Pos,
        (store, place): (Op, Place),
    ) {
        if let Some((op @ ("??" | "&&" | "||"), at)) = update {
            let end = self.emit(
                at,
                Op::SkipStore {
                    op,
                    saved,
                    target: 0,
                },
            );
            self.stored(scope, rhs, Some(place));
            self.emit(pos, store);
            self.patch(end);
            return;
        }
        if let Some((op, at)) = update {
            self.expr(scope, rhs, false);
            let literal = literal_side(None, Some(rhs));
            self.emit(at, Op::Binary(BinaryOp::decode(op), literal, None));
        } else {
            self.stored(scope, rhs, Some(place));
        }
        self.emit(pos, store);
    }

    fn branch_unless(&mut self, scope: &Scope, test: &Expr, pos: Pos) -> usize {
        let start = self.code.len();
        self.expr(scope, test, false);
        // A comparison returns a bool or fails at its own operator. For all
        // other expressions retain the condition's separate bool check and span.
        use BinaryOp::{Eq, Ge, Gt, Le, Lt, Ne};
        let comparison = |op: BinaryOp| matches!(op, Eq | Ne | Lt | Le | Gt | Ge);
        let branch = match &self.code[start..] {
            [(_, Op::LocalBinaryInt(i, cmp, n, None))] if comparison(*cmp) => {
                Op::JumpUnlessLocalInt(*i, *cmp, *n, 0)
            }
            [(_, Op::LocalBinaryLocal(i, cmp, j, None))] if comparison(*cmp) => {
                Op::JumpUnlessLocalLocal(*i, *cmp, *j, 0)
            }
            _ => return self.emit(pos, Op::JumpUnless(0)),
        };
        self.code[start].1 = branch;
        start
    }

    // An explicit nominal local (including `this`) is checked on every
    // bind and assignment. Subclasses retain all parent field slots. A
    // missing or dynamic field must still go through the normal lookup.
    fn local_property(
        &self,
        scope: &Scope,
        target: &Expr,
        name: &str,
    ) -> Option<(usize, Option<usize>)> {
        let Expression::Name(receiver) = &target.kind else {
            return None;
        };
        let local = scope.lookup(receiver, target.pos).ok()??;
        let slot = match local.ty {
            Type::Struct(id) => self.layouts.get(&id).and_then(|def| def.slot(name)),
            _ => None,
        };
        Some((local.index, slot))
    }

    // The declared type of a slot found by `local_property`.
    fn u64_field(&self, scope: &Scope, target: &Expr, slot: usize) -> bool {
        let Expression::Name(name) = &target.kind else {
            return false;
        };
        matches!(scope.lookup(name, target.pos), Ok(Some(local))
            if matches!(local.ty, Type::Struct(id) if self
                .layouts
                .get(&id)
                .is_some_and(|def| crate::unsigned::u64_context(&def.field_types()[slot]))))
    }

    fn expr(&mut self, scope: &Scope, expr: &Expr, tail: bool) {
        let pos = expr.pos;
        let op = match &expr.kind {
            Expression::Literal(v) => Op::Push(v.clone()),
            Expression::Name(name) if name == "#receiver" => return,
            Expression::Name(name) => match scope.lookup(name, pos) {
                Ok(Some(local)) => Op::Local(local.index),
                Ok(None) => Op::Global(ReadSite::new(name)),
                Err(e) => Op::Fail(e.message),
            },
            // The VM already enforces annotations on stores, arguments and returns.
            Expression::Unary(op, e) if crate::syntax::nullable::cast(op).is_some() => {
                return self.expr(scope, e, tail);
            }
            Expression::Unary("#bool", e) => {
                self.expr(scope, e, false);
                Op::Cast(Type::Bool)
            }
            Expression::Unary("#loan_i32", e) => {
                self.expr(scope, e, false);
                Op::Cast(Type::I32)
            }
            Expression::Unary("#unchecked", e) => {
                let Expression::Unary(operation, e) = &e.kind else {
                    unreachable!()
                };
                let Expression::Name(name) = &e.kind else {
                    unreachable!()
                };
                self.expr(scope, e, false);
                Op::UncheckedResult(ReadSite::new(name), operation)
            }
            Expression::Unary(op, e) => {
                if let Expression::Name(name) = &e.kind
                    && let Ok(Some(local)) = scope.lookup(name, e.pos)
                {
                    Op::LocalUnary(local.index, op)
                } else {
                    self.expr(scope, e, false);
                    Op::Unary(op)
                }
            }
            Expression::Binary(op, ..) | Expression::Arithmetic(op, _) => {
                let (a, b) = expr.kind.operands();
                let site = |name: &str, tail| {
                    Box::new(MethodSite::new(
                        CallSite {
                            spread: false,
                            name: name.into(),
                            argc: 2,
                            named: None,
                            tail,
                            target: None,
                            literals: 0,
                        },
                        None,
                    ))
                };
                let method = match &expr.kind {
                    Expression::Arithmetic(op, _) => crate::syntax::infix_method(op),
                    _ => None,
                };
                let method = match method {
                    Some("compareTo") => {
                        // Keep fused branches for checked numeric locals. Otherwise
                        // evaluate the pair once and dispatch only for objects.
                        let numeric = matches!(&a.kind, Expression::Name(n) if scope.lookup(n, a.pos).ok().flatten()
                            .is_some_and(|local| matches!(local.ty, Type::I32 | Type::I64 | Type::U64 | Type::Number)));
                        if !numeric {
                            self.expr(scope, a, false);
                            self.expr(scope, b, false);
                            let cmp = BinaryOp::decode(op);
                            let literal = literal_side(Some(a), Some(b));
                            self.emit(pos, Op::OrderCall(cmp, literal, site("compareTo", false)));
                            self.emit(pos, Op::OrderResult(cmp));
                            return;
                        }
                        None
                    }
                    other => other.map(|name| site(name, tail)),
                };
                let op = BinaryOp::decode(op);
                let start = self.code.len();
                self.expr(scope, a, false);
                self.expr(scope, b, false);
                // Fuse only when the *entire* operand pair is two pure loads.
                // In particular, never fold the last branch of a conditional.
                let fused = match &self.code[start..] {
                    [(_, Op::Local(i)), (_, Op::Push(Value::Int(n)))] => {
                        Op::LocalBinaryInt(*i, op, *n, method)
                    }
                    [(_, Op::Local(i)), (_, Op::Local(j))] => {
                        Op::LocalBinaryLocal(*i, op, *j, method)
                    }
                    _ => {
                        let literal = literal_side(Some(a), Some(b));
                        self.emit(pos, Op::Binary(op, literal, method));
                        return;
                    }
                };
                self.code.truncate(start);
                fused
            }
            Expression::ShortCircuit(op @ ("&&" | "||"), left, right) => {
                let no = self.branch_unless(scope, left, left.pos);
                let and = *op == "&&";
                if and {
                    self.expr(scope, right, false);
                    self.emit(right.pos, Op::Cast(Type::Bool));
                } else {
                    self.emit(pos, Op::Push(Value::Bool(true)));
                }
                let end = self.emit(pos, Op::Jump(0));
                self.patch(no);
                if and {
                    self.emit(pos, Op::Push(Value::Bool(false)));
                } else {
                    self.expr(scope, right, false);
                    self.emit(right.pos, Op::Cast(Type::Bool));
                }
                self.patch(end);
                return;
            }
            Expression::ShortCircuit(op, left, right) => {
                self.expr(scope, left, false);
                let end = self.emit(
                    pos,
                    Op::JumpNullish {
                        optional: *op == "?.",
                        target: 0,
                    },
                );
                self.expr(scope, right, tail);
                self.patch(end);
                return;
            }
            Expression::Choose(test, yes, no) => {
                let branch = self.branch_unless(scope, test, pos);
                self.expr(scope, yes, tail);
                let end = self.emit(pos, Op::Jump(0));
                self.patch(branch);
                self.expr(scope, no, tail);
                self.patch(end);
                return;
            }
            Expression::Template(parts) => {
                for part in parts {
                    self.expr(scope, part, false);
                    // Snapshot each value before a later interpolation can mutate it.
                    if !matches!(&part.kind, Expression::Literal(Value::Text(_))) {
                        self.emit(part.pos, Op::ToText);
                    }
                }
                Op::JoinText(parts.len())
            }
            Expression::Spread(kind, values) => {
                use crate::syntax::SpreadKind;
                self.emit(
                    pos,
                    match kind {
                        SpreadKind::Array(_) => Op::MakeArray(0),
                        SpreadKind::Object(_) => Op::MakeObject(Vec::new()),
                    },
                );
                for (i, value) in values.iter().enumerate() {
                    self.expr(scope, value, false);
                    self.emit(
                        value.pos,
                        match kind {
                            SpreadKind::Array(flags) => Op::ArrayPart(flags[i]),
                            SpreadKind::Object(keys) => Op::ObjectPart(keys[i].clone()),
                        },
                    );
                }
                return;
            }
            Expression::Array(elements) => {
                for elem in elements {
                    self.expr(scope, elem, false);
                }
                let literals: Box<[usize]> = (0..elements.len())
                    .filter(|&i| literal_side(None, Some(&elements[i])) == Literal::Right)
                    .collect();
                if !literals.is_empty() && literals.len() < elements.len() {
                    self.emit(pos, Op::MakeArray(elements.len()));
                    Op::AdaptArray(literals)
                } else {
                    Op::MakeArray(elements.len())
                }
            }
            Expression::Record(kind, fields) => match kind {
                RecordKind::Struct(def) => {
                    for field in fields {
                        let slot = def.slot(&field.name).unwrap();
                        self.expr_contextual(scope, &field.value, &def.field_types()[slot], false);
                    }
                    Op::MakeStruct(
                        Rc::clone(def),
                        fields
                            .iter()
                            .map(|field| (def.slot(&field.name).unwrap(), field.pos))
                            .collect(),
                    )
                }
                RecordKind::Object => {
                    for field in fields {
                        self.expr(scope, &field.value, false);
                    }
                    Op::MakeObject(fields.iter().map(|field| field.name.clone()).collect())
                }
                RecordKind::Named(_) => unreachable!("structs are resolved before compilation"),
            },
            Expression::Index(target, idx) => {
                self.expr(scope, target, false);
                self.expr(scope, idx, false);
                Op::Index
            }
            Expression::Property(target, prop) => match self.local_property(scope, target, prop) {
                Some((i, Some(slot))) => Op::LocalField(i, slot),
                Some((i, None)) => Op::LocalProperty(i, prop.clone()),
                None => {
                    self.expr(scope, target, false);
                    Op::Property(prop.clone())
                }
            },
            Expression::MethodCall { method: name, args } | Expression::Call(name, args) => {
                let method = matches!(expr.kind, Expression::MethodCall { .. });
                if !method {
                    if let Some(kind) = loan::Kind::from_name(name) {
                        let op = self.loan(scope, kind, args, pos);
                        self.emit(pos, op);
                        return;
                    }
                    let failure = match scope.lookup(name, pos) {
                        Err(e) => Some(e.message),
                        Ok(Some(_)) => Some(format!("'{name}' is not callable")),
                        Ok(None) => None,
                    };
                    if let Some(message) = failure {
                        self.emit(pos, Op::Fail(message));
                        return;
                    }
                }
                // For methods values[0] evaluates the receiver exactly once,
                // before any argument can mutate or rebind it.
                let signature = (!method).then(|| self.functions.get(name)).flatten();
                let spread = !args.spreads.is_empty();
                if spread {
                    self.emit(pos, Op::MakeArray(0));
                    for (&expand, arg) in args.spreads.iter().zip(&args.values) {
                        self.expr(scope, arg, false);
                        self.emit(arg.pos, Op::ArrayPart(expand));
                    }
                } else {
                    let positional = args.values.len() - args.named.len();
                    for (index, arg) in args.values.iter().enumerate() {
                        let expected = signature.and_then(|params| {
                            if index < positional {
                                params.get(index).map(|(_, ty)| ty)
                            } else {
                                let label = &args.named[index - positional].0;
                                params
                                    .iter()
                                    .find(|(name, _)| name == label)
                                    .map(|(_, ty)| ty)
                            }
                        });
                        if let Some(expected) = expected {
                            self.expr_contextual(scope, arg, expected, false);
                        } else if method && name == "push" && index == 1 && args.values.len() == 2 {
                            // An array takes the value like an element write.
                            self.stored(scope, arg, Some(Place::Push));
                        } else {
                            self.expr(scope, arg, false);
                        }
                    }
                }
                let parent = name.strip_prefix("#super.");
                let site = CallSite {
                    spread,
                    name: parent.unwrap_or(name).to_owned(),
                    argc: if spread { 1 } else { args.values.len() },
                    named: NamedArgs::new(&args.named),
                    tail,
                    target: None,
                    literals: if spread {
                        0
                    } else {
                        CallSite::literals(&args.values)
                    },
                };
                if method {
                    Op::MethodCall(Box::new(MethodSite::new(
                        site,
                        parent.and(self.super_class),
                    )))
                } else {
                    Op::Call(Box::new(site))
                }
            }
        };
        self.emit(pos, op);
    }

    fn loan(&mut self, scope: &Scope, kind: loan::Kind, args: &CallArgs, pos: Pos) -> Op {
        let (operands, message) = match kind.operands(args, pos) {
            Ok(call) => call,
            Err(error) => return Op::Fail(error.message),
        };
        for arg in operands {
            self.expr(scope, arg, false);
        }
        if let Some(message) = message {
            Op::LoanCompare {
                kind,
                message: Rc::clone(message),
            }
        } else {
            match kind {
                loan::Kind::Scalar => Op::LoanScalar,
                loan::Kind::Index => Op::LoanIndex,
                loan::Kind::Range => Op::LoanRange,
                loan::Kind::Offset => Op::LoanOffset,
                _ => unreachable!("comparison without diagnostic"),
            }
        }
    }

    fn destructure(&mut self, scope: &Scope, pattern: &Pattern, rhs: &Expr) {
        self.expr(scope, rhs, false);
        self.emit(pattern.pos, Op::PatternCheck(pattern.kind));
        // Keep the RHS and each intermediate read on the stack until all
        // defaults have run. Earlier leaves are visible by their slot.
        let mut temps = Scope::new(Some(scope), &[]);
        temps.slots += 1;
        let mut parents = vec![0];
        let mut leaves = Vec::new();
        for (i, step) in pattern.reads.iter().enumerate() {
            parents.truncate(step.depth + 1);
            let read = self.emit(
                step.pos,
                Op::PatternRead {
                    offset: i + 1 - parents[step.depth],
                    reads: pattern.reads.clone(),
                    step: i,
                    missing: 0,
                },
            );
            if let Some(default) = &step.default {
                let end = self.emit(step.pos, Op::Jump(0));
                self.patch(read);
                self.expr(&temps, default, false);
                self.patch(end);
            }
            if let Some((kind, at)) = step.nested {
                self.emit(at, Op::PatternCheck(kind));
                parents.push(i + 1);
                temps.slots += 1;
            } else {
                temps.define(&pattern.bindings[leaves.len()].name, Type::Dynamic, false);
                leaves.push(i + 1);
            }
        }
        self.emit(
            pattern.pos,
            Op::PatternFinish(pattern.reads.len() + 1, leaves),
        );
    }

    fn leave(&mut self, pos: Pos, saved: usize) {
        if self.pending > saved {
            self.emit(pos, Op::Leave(self.pending - saved));
            self.pending = saved;
        }
    }

    fn block(&mut self, pos: Pos, parent: &Scope, body: &[Stmt]) -> Result<()> {
        let mut scope = Scope::new(Some(parent), body);
        let saved = self.pending;
        for stmt in body {
            self.statement(&mut scope, stmt)?;
        }
        self.leave(pos, saved);
        if scope.slots > parent.slots {
            self.emit(pos, Op::Truncate(parent.slots));
        }
        Ok(())
    }

    fn compile_loop<'a>(
        &mut self,
        pos: Pos,
        scope: &mut Scope<'a>,
        test: LoopTest<'_>,
        step: Option<&'a Stmt>,
        body: &[Stmt],
    ) -> Result<()> {
        let start = self.code.len();
        let mut control = Control {
            slots: scope.slots,
            pending: self.pending,
            breaks: Vec::new(),
            continues: Some(Vec::new()),
        };
        if let LoopTest::Before(test) = test {
            control.breaks.push(self.branch_unless(scope, test, pos));
        }
        self.controls.push(control);
        self.block(pos, scope, body)?;
        let mut current = self.controls.pop().unwrap();
        // Both normal completion and continue leave the body scope before
        // the for step or do-while condition.
        for jump in current.continues.unwrap() {
            self.patch(jump);
        }
        if let Some(step) = step {
            self.statement(scope, step)?;
        }
        if let LoopTest::After(test) = test {
            current
                .breaks
                .push(self.branch_unless(scope, test, test.pos));
        }
        self.emit(pos, Op::Jump(start));
        for jump in current.breaks {
            self.patch(jump);
        }
        Ok(())
    }

    fn compile_for_in(
        &mut self,
        scope: &Scope,
        source: &Expr,
        end: Option<&Expr>,
        indexed: bool,
        body: &[Stmt],
    ) -> Result<()> {
        let pos = source.pos;
        self.expr(scope, source, false);
        if let Some(end) = end {
            self.expr(scope, end, false);
        }
        self.emit(
            pos,
            Op::IterStart {
                range: end.is_some(),
            },
        );
        let next = self.emit(pos, Op::IterNext { indexed, exit: 0 });
        self.controls.push(Control {
            slots: scope.slots,
            pending: self.pending,
            breaks: vec![next],
            continues: Some(Vec::new()),
        });
        // The hidden inputs are recreated on every step. The parser prepends
        // ordinary declarations so pattern reads share the usual checks.
        let mut header = Scope::new(Some(scope), &[]);
        header.define("#item", Type::Dynamic, false);
        if indexed {
            header.define("#index", Type::I32, false);
        }
        let mut iteration = Scope::new(Some(&header), body);
        for stmt in body {
            self.statement(&mut iteration, stmt)?;
        }
        let control = self.controls.pop().unwrap();
        self.leave(pos, control.pending);
        self.emit(pos, Op::Truncate(scope.slots));
        for jump in control.continues.unwrap() {
            self.patch(jump);
        }
        self.emit(pos, Op::Jump(next));
        for jump in control.breaks {
            self.patch(jump);
        }
        self.emit(pos, Op::EndIter);
        Ok(())
    }

    fn compile_switch(
        &mut self,
        pos: Pos,
        scope: &Scope,
        value: &Expr,
        arms: &[SwitchArm],
    ) -> Result<()> {
        // The discriminant stays on the stack only during dispatch. Every
        // arm starts with the original stack layout, including on fallthrough.
        self.expr(scope, value, false);
        let mut entries = Vec::with_capacity(arms.len());
        for arm in arms {
            entries.push(arm.test.as_ref().map(|test| {
                self.expr(scope, test, false);
                let literal = literal_side(None, Some(test));
                self.emit(test.pos, Op::JumpCase(0, literal))
            }));
        }
        self.emit(pos, Op::Discard);
        let fallback = self.emit(pos, Op::Jump(0));
        let mut has_default = false;
        self.controls.push(Control {
            slots: scope.slots,
            pending: self.pending,
            breaks: Vec::new(),
            continues: None,
        });
        for (arm, entry) in arms.iter().zip(entries) {
            has_default |= entry.is_none();
            self.patch(entry.unwrap_or(fallback));
            self.block(pos, scope, &arm.body)?;
        }
        if !has_default {
            self.patch(fallback);
        }
        for jump in self.controls.pop().unwrap().breaks {
            self.patch(jump);
        }
        Ok(())
    }

    fn statement<'a>(&mut self, scope: &mut Scope<'a>, stmt: &'a Stmt) -> Result<()> {
        let pos = stmt.pos;
        match &stmt.kind {
            Statement::Function(..) | Statement::StructDecl(..) => {
                unreachable!("only top-level functions and structs are parsed")
            }
            Statement::Define(p, mutable, expr) => {
                // Keep the initializer's value on the stack as the next local slot.
                self.expr_contextual(scope, expr, &p.ty, false);
                if p.ty != Type::Dynamic {
                    self.emit(pos, Op::Cast(p.ty.clone()));
                }
                scope.define(&p.name, p.ty.clone(), *mutable);
            }
            Statement::DefinePattern(pattern, mutable, rhs) => {
                self.destructure(scope, pattern, rhs);
                for binding in &pattern.bindings {
                    scope.define(&binding.name, Type::Dynamic, *mutable);
                }
            }
            Statement::Assign(name, expr) => {
                let local = scope.lookup(name, pos);
                if let Ok(Some(v)) = &local {
                    self.expr_contextual(scope, expr, &v.ty, false);
                } else {
                    self.stored(scope, expr, Some(Place::Global(name.clone())));
                }
                let op = match local {
                    Ok(Some(v)) if v.mutable => Op::SetLocal(v.index, v.ty),
                    Ok(Some(_)) => Op::Fail(format!("cannot assign to const '{name}'")),
                    Ok(None) if self.imports.contains_key(name) => {
                        return Err(read_only_import(name, pos));
                    }
                    Ok(None) => Op::SetGlobal(name.clone()),
                    Err(e) => Op::Fail(e.message),
                };
                self.emit(pos, op);
            }
            Statement::AssignIndex {
                target,
                index,
                rhs,
                update,
            } => {
                self.expr(scope, target, false);
                self.expr(scope, index, false);
                if let Some(update) = update {
                    self.emit(update.index_pos, Op::ReadIndexForUpdate);
                }
                self.update_store(
                    scope,
                    rhs,
                    update.as_ref().map(|u| (u.op, u.op_pos)),
                    2,
                    pos,
                    (Op::AssignIndex, Place::Index),
                );
            }
            Statement::AssignProperty {
                target,
                name,
                access_pos,
                rhs,
                update,
            } => {
                // The RHS may mutate this object but cannot rebind a local
                // in its caller. Read the original field before any RHS code.
                let (store, place) =
                    if let Some((i, Some(slot))) = self.local_property(scope, target, name) {
                        if update.is_some() {
                            self.emit(*access_pos, Op::LocalField(i, slot));
                        }
                        let wide = self.u64_field(scope, target, slot);
                        (Op::AssignLocalField(i, slot), Place::Known(wide))
                    } else {
                        self.expr(scope, target, false);
                        if update.is_some() {
                            self.emit(*access_pos, Op::ReadPropertyForUpdate(name.clone()));
                        }
                        (
                            Op::AssignProperty(name.clone()),
                            Place::Property(name.clone()),
                        )
                    };
                let saved = usize::from(matches!(store, Op::AssignProperty(_)));
                self.update_store(scope, rhs, *update, saved, *access_pos, (store, place));
            }
            Statement::Block(body) => self.block(pos, scope, body)?,
            Statement::Try(body, handler) => {
                let saved = self.pending;
                let enter = self.emit(pos, Op::Protect(0));
                self.pending += 1;
                self.block(pos, scope, body)?;
                self.leave(pos, saved);
                let end = self.emit(pos, Op::Jump(0));
                self.patch(enter);
                let mut header = Scope::new(Some(scope), &[]);
                header.define("#caught", Type::String, false);
                self.block(pos, &header, handler)?;
                self.emit(pos, Op::Truncate(scope.slots));
                self.patch(end);
            }
            Statement::Throw(expr) => {
                self.expr(scope, expr, false);
                self.emit(pos, Op::Throw);
            }
            Statement::If(test, yes, no) => {
                let branch = self.branch_unless(scope, test, pos);
                self.block(pos, scope, yes)?;
                if no.is_empty() {
                    self.patch(branch);
                } else {
                    let end = self.emit(pos, Op::Jump(0));
                    self.patch(branch);
                    self.block(pos, scope, no)?;
                    self.patch(end);
                }
            }
            Statement::While(test, body) => {
                self.compile_loop(pos, scope, LoopTest::Before(test), None, body)?;
            }
            Statement::DoWhile(test, body) => {
                self.compile_loop(pos, scope, LoopTest::After(test), None, body)?;
            }
            Statement::Switch(value, arms) => self.compile_switch(pos, scope, value, arms)?,
            Statement::ForIn {
                source,
                end,
                indexed,
                body,
            } => {
                self.compile_for_in(scope, source, end.as_ref(), *indexed, body)?;
            }
            Statement::For {
                init,
                test,
                step,
                body,
            } => {
                let init = init
                    .as_deref()
                    .map(std::slice::from_ref)
                    .unwrap_or_default();
                let mut header = Scope::new(Some(scope), init);
                for stmt in init {
                    self.statement(&mut header, stmt)?;
                }
                self.compile_loop(
                    pos,
                    &mut header,
                    LoopTest::Before(test),
                    step.as_deref(),
                    body,
                )?;
                if header.slots > scope.slots {
                    self.emit(pos, Op::Truncate(scope.slots));
                }
            }
            Statement::Break | Statement::Continue => {
                // These jumps bypass every intervening block's normal cleanup.
                let is_break = matches!(stmt.kind, Statement::Break);
                let current = self
                    .controls
                    .iter_mut()
                    .rfind(|target| is_break || target.continues.is_some())
                    .unwrap();
                if self.pending > current.pending {
                    self.code
                        .push((pos, Op::Leave(self.pending - current.pending)));
                }
                if scope.slots > current.slots {
                    self.code.push((pos, Op::Truncate(current.slots)));
                }
                let jumps = if is_break {
                    &mut current.breaks
                } else {
                    current.continues.as_mut().unwrap()
                };
                jumps.push(self.code.len());
                self.emit(pos, Op::Jump(0));
            }
            Statement::Return(expr) => {
                let result = self.result.clone();
                self.expr_contextual(scope, expr, &result, self.pending == 0);
                self.emit(pos, Op::Return(self.pending));
            }
            Statement::Defer { on_error, call } => {
                if let Expression::Call(name, _) = &call.kind
                    && matches!(name.as_str(), "#parallelAll" | "#parallel")
                {
                    self.emit(pos, Op::EnterGroup(name == "#parallel"));
                    self.pending += 1;
                    return Ok(());
                }
                // Compile the arguments normally. Save just the terminal call
                // for execution in its original module, not a caller frame.
                self.expr(scope, call, false);
                let Some((at, Op::Call(_))) = self.code.last() else {
                    // A lexical lookup failure has already emitted Op::Fail.
                    debug_assert!(matches!(self.code.last(), Some((_, Op::Fail(_)))));
                    return Ok(());
                };
                let at = *at;
                let (_, Op::Call(site)) = self.code.pop().unwrap() else {
                    unreachable!()
                };
                let argc = site.argc;
                let action = if site.name == "#print" {
                    vec![(at, Op::Print(argc))]
                } else {
                    vec![(at, Op::Call(site)), (at, Op::Discard)]
                };
                self.emit(
                    pos,
                    Op::Defer {
                        argc,
                        on_error: *on_error,
                        action: Rc::new(action),
                    },
                );
                self.pending += 1;
            }
            Statement::Print(args) => {
                for arg in args {
                    self.expr(scope, arg, false);
                }
                self.emit(pos, Op::Print(args.len()));
            }
            Statement::Evaluate(expr) => {
                self.expr(scope, expr, false);
                self.emit(pos, Op::Discard);
            }
        }
        Ok(())
    }
}

fn read_only_import(name: &str, pos: Pos) -> crate::lexer::Error {
    pos.error(format!("cannot assign to read-only import '{name}'"))
}

struct Function {
    rest: bool,
    names: Vec<String>,
    params: Vec<Type>,
    // Leading dynamic parameters never require conversion or array constraints.
    first_typed: usize,
    patterned: bool,
    result: Type,
    code: Code,
    // A call jumps directly to its first omitted parameter, or past the
    // entire prologue for a full-arity call. No sentinel values on the stack.
    default_entries: Vec<usize>,
    body_entry: usize,
}

impl Function {
    fn entry_at(&self, prefix: usize) -> usize {
        if self.patterned {
            // Required patterns must run even when all arguments are explicit.
            0
        } else if prefix == self.params.len() {
            self.body_entry
        } else {
            let required = self.params.len() - self.default_entries.len();
            self.default_entries[prefix - required]
        }
    }

    fn entry(&self, name: &str, argc: usize, pos: Pos) -> Result<usize> {
        let total = self.params.len();
        let required = total - self.default_entries.len();
        if (required..=total).contains(&argc) {
            return Ok(self.entry_at(argc));
        }
        Err(Param::call_arity_error(
            name,
            &self.names,
            required,
            argc,
            pos,
        ))
    }
}

impl CallSite {
    /// The entry for `argc` arguments, after a spread or rest is packed.
    fn entry(&self, f: &Function, argc: usize, pos: Pos) -> Result<usize> {
        f.entry(&self.name, argc, pos).map_err(|err| {
            if self.spread || f.rest {
                pos.error(format!("wrong argument count for '{}'", self.name))
            } else {
                err
            }
        })
    }
}

struct Binding {
    name: String,
    data_id: Option<(usize, Builtin)>,
    ty: Type,
    mutable: bool,
    value: Option<Value>,
}

impl Binding {
    fn read(&self, pos: Pos) -> Result<&Value> {
        self.value.as_ref().ok_or_else(|| {
            pos.error(format!(
                "cannot access '{}' before initialization",
                self.name
            ))
        })
    }

    fn assign(&mut self, value: Value, pos: Pos, undo: &mut ArrayConstraintUndo) -> Result<()> {
        self.read(pos)?;
        if !self.mutable {
            return Err(pos.error(format!("cannot assign to const '{}'", self.name)));
        }
        self.value = Some(value.cast(&self.ty, pos, undo)?);
        Ok(())
    }
}

type Globals = Vec<Binding>;
// Local binding -> (defining module, exported name). Exports are local
// declarations, so even a renamed import needs only one lookup.
type Imports = HashMap<String, (usize, String)>;

struct Namespace {
    source: String,
    loans: crate::safety::functions::Scope,
    imports: Imports,
    exports: HashSet<String>,
    global_slots: HashMap<String, usize>,
    functions: HashMap<String, usize>,
    builtins: &'static [Builtin],
    bodies: Vec<Function>,
    structs: Structs,
    classes: Classes,
}

impl Namespace {
    fn new(source: String) -> Self {
        Self {
            source,
            imports: Imports::new(),
            loans: Default::default(),
            exports: HashSet::new(),
            global_slots: HashMap::new(),
            functions: HashMap::new(),
            builtins: &[],
            bodies: Vec::new(),
            structs: Structs::new(),
            classes: Classes::default(),
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.imports.contains_key(name)
            || self.loans.aliases.contains_key(name)
            || self.global_slots.contains_key(name)
            || self.functions.contains_key(name)
            || self.structs.contains_key(name)
    }

    fn builtin(&self, name: &str) -> Option<Builtin> {
        self.builtins.iter().copied().find(|f| f.name() == name)
    }

    fn definition<'a>(&'a self, module: usize, name: &'a str) -> (usize, &'a str) {
        match self.imports.get(name) {
            Some((id, exported)) => (*id, exported),
            None => (module, name),
        }
    }
}

struct Prepared {
    namespace: Namespace,
    methods: HashMap<StructId, Methods>,
    globals: Globals,
    init: Code,
}

// Slot zero is the persistent virtual entry for eval/REPL. File modules get
// stable indices and their own namespace. Storage is separate so VM frames can
// borrow compiled functions while executing writes to any module's globals.
const SESSION: usize = 0;

#[derive(Clone, Copy)]
enum MethodTarget {
    Body(usize),      // function slot within the declaring module
    Component(usize), // private field slot; continue on that instance
}

struct Methods {
    module: usize,
    parent: Option<StructId>,
    slots: HashMap<String, MethodTarget>,
}

impl Methods {
    fn find<'a>(
        &'a self,
        name: &str,
        table: impl Fn(StructId) -> Option<&'a Self>,
    ) -> Option<(usize, MethodTarget)> {
        let mut current = self;
        loop {
            if let Some(target) = current.slots.get(name) {
                return Some((current.module, *target));
            }
            current = table(current.parent?)?;
        }
    }
}

pub struct Vm {
    collections: HashMap<String, CollectionFamily>,
    json: bool,
    modules: Vec<Namespace>,
    // Indexed by nominal identity, not by the caller's spelling or imports.
    methods: HashMap<StructId, Methods>,
    globals: Vec<Globals>,
    loaded: HashMap<PathBuf, usize>,
    next_struct: usize,
    next_run: usize,
}

/// A file VM holding dependencies prepared by earlier checks, with each
/// one's identity and the struct counter before it.
#[derive(Default)]
pub(crate) struct Warm {
    vm: Vm,
    ids: Vec<(u64, usize)>,
}

impl Default for Vm {
    fn default() -> Self {
        Self {
            collections: HashMap::new(),
            json: false,
            modules: vec![Namespace::new("<eval>".into())],
            methods: HashMap::new(),
            globals: vec![Globals::new()],
            loaded: HashMap::new(),
            next_struct: 0,
            next_run: 0,
        }
    }
}

struct Frame<'a> {
    code: &'a Code,
    module: usize,
    source: usize,
    pc: usize,
    base: usize,
    cursor_base: usize,
    result: &'a Type,
    // A typed interface bridge can tail-call a dynamic implementation. Its
    // return conversion must still run at the original source location.
    deferred_return: Option<(usize, Pos)>,
}

impl Vm {
    pub(crate) fn with_json(mut self, json: bool) -> Self {
        self.json = json;
        self
    }

    fn run(
        &mut self,
        module: usize,
        code: &Code,
        out: &mut impl Write,
        discard_failed_scope: impl FnOnce(&mut Self),
    ) -> ModuleResult<()> {
        let mut active = module;
        // Each initializer and the session entry commit independently. In
        // particular a failed importer must not undo a successful dependency.
        let mut undo = ArrayConstraintUndo::new(self.next_run);
        self.next_run += 1;
        let mut runtime = Runtime {
            running_tasks: false,
            modules: &self.modules,
            methods: &self.methods,
            globals: &mut self.globals,
            next_run: self.next_run,
        };
        cleanup::Execution::default()
            .run(&mut runtime, module, code, &mut active, out, &mut undo)
            .map_err(|e| {
                let err = ModuleError::runtime(&self.modules[active].source, e);
                discard_failed_scope(self);
                undo.restore(
                    self.globals
                        .iter()
                        .flatten()
                        .filter_map(|binding| Some((binding.value.as_ref()?, &binding.ty))),
                );
                err
            })
    }
}

// Borrow both operands in place instead of moving two Values out of the stack.
// Consume them even on failure, before unwinding runs any pending cleanups.
#[inline]
fn binary_on_stack(stack: &mut Vec<Value>, op: BinaryOp, literal: Literal, pos: Pos) -> Result<()> {
    let lhs = stack.len() - 2;
    let result = if literal == Literal::Neither {
        stack[lhs].binary(op, &stack[lhs + 1], pos)
    } else {
        stack[lhs].binary_literal(op, &stack[lhs + 1], literal, pos)
    };
    stack.truncate(lhs);
    stack.push(result?);
    Ok(())
}

// A fused local-and-integer operation: the integer is always a literal.
#[inline]
fn local_int(lhs: &Value, op: BinaryOp, rhs: &Value, pos: Pos) -> Result<Value> {
    if matches!(lhs, Value::ULong(_)) {
        lhs.binary_literal(op, rhs, Literal::Right, pos)
    } else {
        lhs.binary(op, rhs, pos)
    }
}

/// The side holding a non-negative integer literal, which adapts to a u64.
fn literal_side(left: Option<&Expr>, right: Option<&Expr>) -> Literal {
    let literal = |e: Option<&Expr>| {
        matches!(
            e.map(|e| &e.kind),
            Some(Expression::Literal(Value::Int(0..) | Value::Long(0..)))
        )
    };
    if literal(right) {
        Literal::Right
    } else if literal(left) {
        Literal::Left
    } else {
        Literal::Neither
    }
}

// Nested cleanups share mutable globals and the same rollback journal. Code
// and method tables remain immutable while any caller holds a frame.
struct Runtime<'a> {
    running_tasks: bool,
    modules: &'a [Namespace],
    methods: &'a HashMap<StructId, Methods>,
    globals: &'a mut [Globals],
    next_run: usize,
}
impl<'vm> Runtime<'vm> {
    // Deferred expressions resolve through Op::Call, while direct imports
    // use Op::Builtin. Both must obey the same scheduling boundary.
    fn network_request(
        &self,
        f: Builtin,
        args: &[Value],
        named: bool,
        pos: Pos,
        cooperative: bool,
    ) -> Result<Option<coroutines::Request>> {
        let Builtin::Net(op) = f else { return Ok(None) };
        if self.running_tasks && !cooperative && op.may_wait() {
            return Err(pos.error("network waits cannot run during coroutine cleanup"));
        }
        if !cooperative {
            return Ok(None);
        }
        f.check(args.len(), named, pos)?;
        Ok(op.event(args, pos)?.map(coroutines::Request::network))
    }

    fn resume<'a>(
        &mut self,
        mut frames: coroutines::Frames<'a>,
        active: &mut usize,
        out: &mut impl Write,
        undo: &mut ArrayConstraintUndo,
        execution: &mut cleanup::Execution,
    ) -> Result<Option<coroutines::Pause<'a>>>
    where
        'vm: 'a,
    {
        loop {
            match self.dispatch(&mut frames, active, out, undo, execution) {
                Ok(pause) => {
                    return Ok(pause.map(|(request, pos)| coroutines::Pause {
                        frames,
                        request,
                        pos,
                    }));
                }
                Err(error) => {
                    let Some((depth, pc, source)) = execution.recover(self, out, undo) else {
                        return Err(error);
                    };
                    while frames.callers.len() > depth {
                        frames.frame = frames.callers.pop().unwrap();
                    }
                    frames.frame.pc = pc;
                    frames.frame.source = source;
                    *active = source;
                    execution.stack.push(Value::Text(error.message.into()));
                }
            }
        }
    }

    fn dispatch<'a>(
        &mut self,
        frames: &mut coroutines::Frames<'a>,
        active: &mut usize,
        out: &mut impl Write,
        undo: &mut ArrayConstraintUndo,
        execution: &mut cleanup::Execution,
    ) -> Result<Option<(coroutines::Request, Pos)>>
    where
        'vm: 'a,
    {
        let cooperative = frames.cooperative;
        let frame = &mut frames.frame;
        let callers = &mut frames.callers;
        // Preserve live locals and iterators across error unwinding. A lease
        // held by either can still be observed by a pending cleanup.
        while let Some((pos, op)) = frame.code.get(frame.pc) {
            let stack = &mut execution.stack;
            let cursors = &mut execution.cursors;
            let named = &mut execution.named;
            frame.pc += 1;
            match op {
                Op::Push(v) => stack.push(v.clone()),
                Op::UncheckedResult(site, operation) => {
                    site.check(
                        stack.last().unwrap(),
                        &self.modules[frame.source].source,
                        *pos,
                        operation,
                    )?;
                }
                Op::Local(i) => stack.push(stack[frame.base + i].clone()),
                Op::Global(site) => {
                    let name = &site.name;
                    let namespace = &self.modules[frame.module];
                    if name == "JSON" && !namespace.contains(name) {
                        stack.push(Value::JsonNamespace);
                        continue;
                    }
                    let (module, original) = namespace.definition(frame.module, name);
                    let slot = self.modules[module]
                        .global_slots
                        .get(original)
                        .ok_or_else(|| pos.error(format!("unknown variable '{name}'")))?;
                    let binding = &self.globals[module][*slot];
                    let value = binding.read(*pos)?;
                    if let Some((_, operation)) = binding.data_id
                        && binding.data_id != site.data_id
                    {
                        site.check(
                            value,
                            &self.modules[frame.source].source,
                            *pos,
                            operation.name(),
                        )?;
                    }
                    stack.push(value.clone());
                }
                Op::GlobalSlot(module, slot) => {
                    stack.push(self.globals[*module][*slot].read(*pos)?.clone());
                }
                Op::DefineGlobal(slot) => {
                    let binding = &mut self.globals[frame.module][*slot];
                    binding.value = Some(stack.pop().unwrap().cast(&binding.ty, *pos, undo)?);
                }
                Op::SetGlobal(name) => {
                    let namespace = &self.modules[frame.module];
                    // A function defined in an earlier REPL submission may
                    // refer to a name that only later became an import.
                    if namespace.imports.contains_key(name) {
                        return Err(read_only_import(name, *pos));
                    }
                    let slot = namespace
                        .global_slots
                        .get(name)
                        .ok_or_else(|| pos.error(format!("unknown variable '{name}'")))?;
                    self.globals[frame.module][*slot].assign(stack.pop().unwrap(), *pos, undo)?;
                }
                Op::SetGlobalSlot(slot) => {
                    self.globals[frame.module][*slot].assign(stack.pop().unwrap(), *pos, undo)?;
                }
                Op::SetLocal(index, ty) => {
                    let value = stack.pop().unwrap();
                    stack[frame.base + index] = if matches!(ty, Type::Dynamic) {
                        value
                    } else {
                        value.cast(ty, *pos, undo)?
                    };
                }
                Op::Cast(ty) => {
                    let value = stack.pop().unwrap().cast(ty, *pos, undo)?;
                    stack.push(value);
                }
                Op::Unary(op) => {
                    let x = stack.pop().unwrap();
                    stack.push(x.unary(op, *pos)?);
                }
                Op::LocalUnary(i, op) => {
                    stack.push(stack[frame.base + i].unary(op, *pos)?);
                }
                Op::OrderResult(cmp) => {
                    let result = stack.pop().unwrap();
                    if !matches!(result, Value::Int(_)) {
                        return Err(pos.error("compareTo must return i32"));
                    }
                    stack.push(result.binary(*cmp, &Value::Int(0), *pos)?);
                }
                Op::Protect(pc) => execution.register(
                    frame.module,
                    true,
                    cleanup::Action::Handler {
                        _groups: crate::stdlib::worker::protect_groups(),
                        depth: callers.len(),
                        pc: *pc,
                        source: frame.source,
                    },
                    0,
                ),
                Op::Throw => {
                    let Some(Value::Text(message)) = stack.pop() else {
                        return Err(pos.error("throw expects a string"));
                    };
                    return Err(pos.error(message.to_string()));
                }
                Op::Jump(ip) => frame.pc = *ip,
                Op::JumpUnless(ip) => {
                    if !stack.pop().unwrap().boolean(*pos)? {
                        frame.pc = *ip;
                    }
                }
                Op::JumpUnlessLocalInt(i, op, n, ip) => {
                    let lhs = &stack[frame.base + i];
                    let rhs = Value::Int(*n);
                    if !local_int(lhs, *op, &rhs, *pos)?.boolean(*pos)? {
                        frame.pc = *ip;
                    }
                }
                Op::JumpUnlessLocalLocal(i, op, j, ip) => {
                    let lhs = &stack[frame.base + i];
                    let rhs = &stack[frame.base + j];
                    if !lhs.binary(*op, rhs, *pos)?.boolean(*pos)? {
                        frame.pc = *ip;
                    }
                }
                Op::SkipStore { op, saved, target } => {
                    let old = stack.pop().unwrap();
                    let take = match *op {
                        "??" => matches!(old, Value::Null),
                        "&&" => old.boolean(*pos)?,
                        "||" => !old.boolean(*pos)?,
                        _ => unreachable!(),
                    };
                    if !take {
                        stack.truncate(stack.len() - saved);
                        frame.pc = *target;
                    }
                }
                Op::JumpUnlessU64(place, target) => {
                    let wide = |ty: &Type| crate::unsigned::u64_context(ty);
                    let binding = |slot: usize| wide(&self.globals[frame.module][slot].ty);
                    let yes = match &**place {
                        Place::GlobalSlot(slot) => binding(*slot),
                        Place::Global(name) => self.modules[frame.module]
                            .global_slots
                            .get(name)
                            .is_some_and(|&slot| binding(slot)),
                        Place::Known(wide) => *wide,
                        Place::Push => stack.last().unwrap().element_type_is(wide),
                        Place::Index => stack[stack.len() - 2].element_type_is(wide),
                        Place::Property(name) => stack.last().unwrap().field_type_is(name, wide),
                    };
                    if !yes {
                        frame.pc = *target;
                    }
                }
                Op::JumpNullish { optional, target } => {
                    if matches!(stack.last(), Some(Value::Null)) == *optional {
                        frame.pc = *target;
                    } else if !optional {
                        stack.pop();
                    }
                }
                Op::JumpCase(ip, literal) => {
                    let test = stack.pop().unwrap();
                    let subject = stack.last().unwrap();
                    if let Value::Bool(true) =
                        subject.binary_literal(BinaryOp::Eq, &test, *literal, *pos)?
                    {
                        stack.pop();
                        frame.pc = *ip;
                    }
                }
                Op::IterStart { range } => {
                    let end = range.then(|| stack.pop().unwrap());
                    let source = stack.pop().unwrap();
                    cursors.push((Cursor::new(source, end, *pos)?, 0usize));
                }
                Op::IterNext { indexed, exit } => {
                    let (cursor, index) = cursors.last_mut().unwrap();
                    if let Some(value) = cursor.next() {
                        stack.push(value);
                        if *indexed {
                            let i = i32::try_from(*index)
                                .map_err(|_| pos.error("iteration index exceeds i32"))?;
                            stack.push(Value::Int(i));
                            *index += 1;
                        }
                    } else {
                        frame.pc = *exit;
                    }
                }
                Op::EndIter => {
                    cursors.pop();
                }
                Op::Truncate(slots) => stack.truncate(frame.base + slots),
                Op::Discard => {
                    stack.pop().unwrap();
                }
                Op::ToText => {
                    let value = stack.pop().unwrap();
                    stack.push(value.into_text());
                }
                Op::JoinText(count) => {
                    let mut text = String::new();
                    for value in stack.drain(stack.len() - count..) {
                        let Value::Text(part) = value else {
                            unreachable!("template parts are strings")
                        };
                        text.push_str(&part);
                    }
                    stack.push(Value::Text(text.into()));
                }
                Op::AdaptArray(literals) => stack.last().unwrap().adapt_literals(literals),
                Op::ArrayPart(spread) => {
                    let value = stack.pop().unwrap();
                    stack.last().unwrap().array_part(value, *spread, *pos)?;
                }
                Op::ObjectPart(key) => {
                    let value = stack.pop().unwrap();
                    stack
                        .last()
                        .unwrap()
                        .object_part(key.as_deref(), value, *pos)?;
                }
                Op::MakeArray(count) => {
                    let elements = stack.drain(stack.len() - count..).collect();
                    stack.push(undo.array(elements));
                }
                Op::MakeStruct(def, slots) => {
                    let values = stack.drain(stack.len() - slots.len()..);
                    let fields = slots
                        .iter()
                        .zip(values)
                        .map(|(&(slot, at), value)| (slot, at, value));
                    let object = Value::structure(Rc::clone(def), fields, undo)?;
                    stack.push(object);
                }
                Op::MakeObject(names) => {
                    let values = stack.split_off(stack.len() - names.len());
                    stack.push(Value::object(names.clone(), values));
                }
                Op::PatternCheck(kind) => {
                    if !matches!(
                        (kind, stack.last().unwrap()),
                        (PatternKind::Array, Value::Array(_))
                            | (PatternKind::Object, Value::Object(_))
                    ) {
                        return Err(pos.error(kind.expected()));
                    }
                }
                Op::PatternRead {
                    offset,
                    reads,
                    step,
                    missing,
                } => {
                    use crate::syntax::PatternRest;
                    let parent = &stack[stack.len() - offset];
                    let step = &reads[*step];
                    if *missing != 0 && !parent.pattern_has(step.field.as_deref(), step.index) {
                        frame.pc = *missing;
                    } else {
                        let value = match &step.rest {
                            Some(PatternRest::Array) => undo.array(
                                parent
                                    .array_elements()
                                    .unwrap()
                                    .get(step.index..)
                                    .unwrap_or_default()
                                    .to_vec(),
                            ),
                            Some(PatternRest::Object(keys)) => parent.object_rest(keys, *pos)?,
                            None => {
                                if let Some(field) = &step.field {
                                    parent.property(field, *pos)?
                                } else {
                                    parent.index(&Value::Int(step.index as i32), *pos)?
                                }
                            }
                        };
                        stack.push(value);
                    }
                }
                Op::PatternFinish(count, leaves) => {
                    let start = stack.len() - count;
                    for (i, j) in leaves.iter().enumerate() {
                        stack.swap(start + i, start + j);
                    }
                    stack.truncate(start + leaves.len());
                }
                Op::Index => {
                    let idx = stack.pop().unwrap();
                    let arr = stack.pop().unwrap();
                    stack.push(arr.index(&idx, *pos)?);
                }
                Op::LoanScalar => {
                    if !matches!(
                        stack.last(),
                        Some(
                            Value::Int(_)
                                | Value::Long(_)
                                | Value::Number(_)
                                | Value::Bool(_)
                                | Value::Text(_)
                        )
                    ) {
                        return Err(pos.error(loan::SCALAR_ERROR));
                    }
                }
                Op::LoanIndex => {
                    let idx = stack.pop().unwrap();
                    let arr = stack.pop().unwrap();
                    if !matches!(arr, Value::Array(_)) {
                        return Err(pos.error(loan::ARRAY_ERROR));
                    }
                    let Value::Int(i) = idx else {
                        return Err(pos.error(loan::INDEX_ERROR));
                    };
                    let len = arr
                        .i32_array_len()
                        .ok_or_else(|| pos.error(loan::ARRAY_ERROR))?;
                    if i < 0 || i as usize >= len {
                        return Err(pos.error("index out of bounds"));
                    }
                    stack.push(idx);
                }
                Op::LoanRange => {
                    let end = stack.pop().unwrap();
                    let start = stack.pop().unwrap();
                    let len = stack
                        .pop()
                        .unwrap()
                        .i32_array_len()
                        .ok_or_else(|| pos.error(loan::ARRAY_ERROR))?;
                    let (Value::Int(lo), Value::Int(hi)) = (start, end) else {
                        return Err(pos.error(loan::INDEX_ERROR));
                    };
                    if lo < 0 || hi < lo || hi as usize > len {
                        return Err(pos.error(loan::RANGE_ERROR));
                    }
                    stack.push(Value::Int(hi));
                }
                Op::LoanOffset => {
                    let offset = stack.pop().unwrap();
                    let end = stack.pop().unwrap();
                    let start = stack.pop().unwrap();
                    let (Value::Int(lo), Value::Int(hi), Value::Int(i)) = (start, end, offset)
                    else {
                        return Err(pos.error(loan::INDEX_ERROR));
                    };
                    // Bounds are already validated. Check before addition so a
                    // hostile index cannot overflow or reach the next span.
                    if i < 0 || i >= hi - lo {
                        return Err(pos.error(loan::OFFSET_ERROR));
                    }
                    stack.push(Value::Int(lo + i));
                }
                Op::LoanCompare { kind, message } => {
                    let start = stack.len() - kind.arity();
                    if kind.conflict(&stack[start..], *pos)? {
                        return Err(pos.error(message.as_ref()));
                    }
                    let operand = stack.pop().unwrap();
                    stack.truncate(start);
                    stack.push(operand);
                }
                Op::ReadIndexForUpdate => {
                    // Retain the destination, but only an owned old value crosses the RHS.
                    let [target, idx] = &stack[stack.len() - 2..] else {
                        unreachable!("index update needs a target and index");
                    };
                    let old = target.index_for_update(idx, *pos)?;
                    stack.push(old);
                }
                Op::Property(prop) => {
                    let obj = stack.pop().unwrap();
                    stack.push(obj.property(prop, *pos)?);
                }
                Op::LocalProperty(i, prop) => {
                    stack.push(stack[frame.base + i].property(prop, *pos)?);
                }
                Op::LocalField(i, slot) => {
                    stack.push(stack[frame.base + i].field_at(*slot));
                }
                Op::AssignLocalField(i, slot) => {
                    let val = stack.pop().unwrap();
                    stack[frame.base + i].set_field_at(*slot, val, *pos, undo)?;
                }
                Op::ReadPropertyForUpdate(prop) => {
                    let old = stack.last().unwrap().property_for_update(prop, *pos)?;
                    stack.push(old);
                }
                Op::AssignProperty(prop) => {
                    let val = stack.pop().unwrap();
                    let obj = stack.pop().unwrap();
                    obj.set_property(prop, val, *pos, undo)?;
                }
                Op::AssignIndex => {
                    let val = stack.pop().unwrap();
                    let idx = stack.pop().unwrap();
                    let arr = stack.pop().unwrap();
                    arr.set_index(&idx, val, *pos, undo)?;
                }
                Op::Print(argc) => cleanup::print(stack.drain(stack.len() - argc..), *pos, out)?,
                Op::Defer {
                    argc,
                    on_error,
                    action,
                } => {
                    execution.register(
                        frame.module,
                        *on_error,
                        cleanup::Action::Call(Rc::clone(action)),
                        *argc,
                    );
                }
                Op::EnterGroup(_) if cooperative => {
                    return Err(
                        pos.error("native parallel groups cannot span coroutine suspension")
                    );
                }
                Op::EnterGroup(fast) => execution.register(
                    frame.module,
                    false,
                    cleanup::Action::Group(*pos, crate::stdlib::worker::Group::enter(*fast)),
                    0,
                ),
                Op::Leave(n) => execution.leave(*n, self, active, out, undo)?,
                Op::Fail(message) => return Err(pos.error(message.clone())),
                Op::DeferOptional(required) => {
                    named.defer_optional(stack, frame.base, *required, callers.len());
                }
                Op::Source(id) => {
                    frame.source = *id;
                    *active = *id;
                }
                Op::Default(slot, end) => {
                    if let Some(value) = named.take(callers.len(), *slot) {
                        stack.push(value);
                        frame.pc = *end;
                    }
                }
                Op::Builtin(f, argc, named) => {
                    let base = stack.len() - argc;
                    if let Some(request) =
                        self.network_request(*f, &stack[base..], *named, *pos, cooperative)?
                    {
                        stack.truncate(base);
                        return Ok(Some((request, *pos)));
                    }
                    let result = f.call(
                        &stack[base..],
                        *named,
                        *pos,
                        &self.modules[frame.source].source,
                        undo,
                    )?;
                    stack.truncate(base);
                    stack.push(result);
                }
                Op::Call(_)
                | Op::MethodCall(_)
                | Op::OrderCall(..)
                | Op::Binary(..)
                | Op::LocalBinaryInt(..)
                | Op::LocalBinaryLocal(..) => {
                    // Scalar fast paths never look up a method. A fused load
                    // materializes its pair only when entering a user frame.
                    let method = match op {
                        Op::Binary(binary, literal, method) => {
                            if method.is_none()
                                || !matches!(stack[stack.len() - 2], Value::Object(_))
                            {
                                binary_on_stack(stack, *binary, *literal, *pos)?;
                                continue;
                            }
                            method.as_deref()
                        }
                        Op::LocalBinaryInt(i, binary, n, method) => {
                            let lhs = &stack[frame.base + i];
                            if method.is_none() || !matches!(lhs, Value::Object(_)) {
                                stack.push(local_int(lhs, *binary, &Value::Int(*n), *pos)?);
                                continue;
                            }
                            stack.extend([lhs.clone(), Value::Int(*n)]);
                            method.as_deref()
                        }
                        Op::LocalBinaryLocal(i, binary, j, method) => {
                            let lhs = &stack[frame.base + i];
                            let rhs = &stack[frame.base + j];
                            if method.is_none() || !matches!(lhs, Value::Object(_)) {
                                stack.push(lhs.binary(*binary, rhs, *pos)?);
                                continue;
                            }
                            stack.extend([lhs.clone(), rhs.clone()]);
                            method.as_deref()
                        }
                        Op::OrderCall(cmp, literal, method) => {
                            if !matches!(stack[stack.len() - 2], Value::Object(_)) {
                                binary_on_stack(stack, *cmp, *literal, *pos)?;
                                frame.pc += 1; // skip the paired OrderResult
                                continue;
                            }
                            Some(method.as_ref())
                        }
                        Op::MethodCall(method) => Some(method.as_ref()),
                        Op::Call(_) => None,
                        _ => unreachable!(),
                    };
                    let site = match (op, method) {
                        (Op::Call(site), _) => site.as_ref(),
                        (_, Some(method)) => &method.call,
                        _ => unreachable!(),
                    };
                    let (module, slot) = if let Some(target) = site.target {
                        target
                    } else if let Some(method) = method {
                        let base = stack.len() - site.argc;
                        let name = &site.name;
                        if let Some(target) =
                            method.lookup(self.methods, self.next_run, &mut stack[base], *pos)?
                        {
                            target
                        } else {
                            if name.starts_with("operator ") {
                                return Err(pos.error(format!("unknown method '{name}'")));
                            }
                            if site.named.is_some() {
                                return Err(pos.error(format!(
                                    "method '{name}' does not accept named arguments"
                                )));
                            }
                            let args = stack.split_off(base + 1);
                            let target = stack.pop().unwrap();
                            if matches!(target, Value::JsonNamespace) {
                                let result = crate::value::json::call(
                                    name,
                                    &args,
                                    method.json_target.as_deref(),
                                    *pos,
                                    undo,
                                    || {
                                        self.modules
                                            .iter()
                                            .flat_map(|m| m.structs.values())
                                            .map(|def| (def.id, Rc::clone(def)))
                                            .collect()
                                    },
                                )?;
                                stack.push(result);
                            } else {
                                stack.push(target.call_method(name, args, *pos, undo)?);
                            }
                            continue;
                        }
                    } else {
                        // Unresolved names can become imports or shadow the builtin
                        // in a later REPL submission. Never cache a transient binding.
                        let namespace = &self.modules[frame.module];
                        let name = &site.name;
                        if site.spread {
                            let (module, original) = namespace.definition(frame.module, name);
                            if !self.modules[module].functions.contains_key(original) {
                                return Err(pos.error("argument spread requires a user function"));
                            }
                        }
                        if cooperative
                            && !namespace.contains(name)
                            && let Some(request) = coroutines::request(site, stack, *pos)?
                        {
                            return Ok(Some((request, *pos)));
                        }
                        if name == "#String" || (name == "String" && !namespace.contains(name)) {
                            site.conversion("String", *pos)?;
                            let value = stack.pop().unwrap();
                            stack.push(value.into_text());
                            continue;
                        }
                        if let Some(ty) = Type::numeric_target(name)
                            && !namespace.contains(name)
                        {
                            let name = name.strip_prefix('#').unwrap_or(name);
                            site.conversion(name, *pos)?;
                            let value = stack.pop().unwrap();
                            stack.push(match crate::value::Unsigned::parse(name) {
                                Some(width) => width.convert(&value, *pos)?,
                                None => value.convert_numeric(&ty, *pos)?,
                            });
                            continue;
                        }
                        let (module, original) = namespace.definition(frame.module, name);
                        if let Some(f) = self.modules[module].builtin(original) {
                            // A fallible binding requires an import visible when
                            // the source is checked, so it is always prelinked.
                            // A later REPL import cannot authorize an old call.
                            if f.pair().is_some() {
                                return Err(f.binding_error(*pos));
                            }
                            // A late REPL import could not be checked when the
                            // function was compiled. Statement and deferred
                            // calls discard the internal status immediately.
                            if f == Builtin::SetExitCode
                                && !matches!(frame.code.get(frame.pc), Some((_, Op::Discard)))
                            {
                                return Err(
                                    pos.error("setExitCode can only be used as a statement")
                                );
                            }
                            let base = stack.len() - site.argc;
                            if let Some(request) = self.network_request(
                                f,
                                &stack[base..],
                                site.named.is_some(),
                                *pos,
                                cooperative,
                            )? {
                                stack.truncate(base);
                                return Ok(Some((request, *pos)));
                            }
                            let result = f.call(
                                &stack[base..],
                                site.named.is_some(),
                                *pos,
                                &self.modules[frame.source].source,
                                undo,
                            )?;
                            stack.truncate(base);
                            stack.push(result);
                            continue;
                        }
                        let slot = self.modules[module]
                            .functions
                            .get(original)
                            .ok_or_else(|| pos.error(format!("unknown function '{name}'")))?;
                        (module, *slot)
                    };
                    let f = &self.modules[module].bodies[slot];
                    // A dynamic tail callee adds no conversion. Carry the
                    // caller's check instead of leaving a stack of bridges.
                    // A subsequent identical typed check supersedes it; two
                    // different concrete checks still need separate frames.
                    let deferred_return = if site.tail && f.result == Type::Dynamic {
                        frame.deferred_return.or_else(|| {
                            if *frame.result == Type::Dynamic {
                                return None;
                            }
                            // A true ternary branch can jump over one or
                            // more false branches on the way to its return.
                            let mut pc = frame.pc;
                            while let Some((_, Op::Jump(end))) = frame.code.get(pc) {
                                debug_assert!(*end > pc);
                                pc = *end;
                            }
                            match frame.code.get(pc) {
                                Some((pos, Op::Return(_))) => Some((frame.source, *pos)),
                                _ => None,
                            }
                        })
                    } else {
                        None
                    };
                    let reuse_frame =
                        site.tail && (&f.result == frame.result || deferred_return.is_some());
                    let result = if deferred_return.is_some() {
                        frame.result
                    } else {
                        &f.result
                    };
                    let depth = callers.len() + usize::from(!reuse_frame);
                    let mut base = stack.len() - site.argc;
                    if site.spread {
                        let packed = stack.pop().unwrap();
                        stack.extend_from_slice(&packed.array_elements().unwrap());
                    }
                    if f.rest && site.named.is_none() {
                        let first = base + f.params.len() - 1;
                        if first <= stack.len() {
                            let tail = stack.split_off(first);
                            stack.push(undo.array(tail));
                        }
                    }
                    let argc = stack.len() - base;
                    let pc = if let Some(labels) = &site.named {
                        let slots = labels.bind(site, f, *pos)?;
                        site.adapt(
                            &mut stack[base..],
                            slots.iter().enumerate().map(|(k, &i)| (k, &f.params[i])),
                        );
                        if depth > 1024 {
                            return Err(pos.error("call depth exceeded"));
                        }
                        named.arrange(stack, &slots, f, depth, *pos, undo)?
                    } else {
                        let pc = site.entry(f, argc, *pos)?;
                        if depth > 1024 {
                            return Err(pos.error("call depth exceeded"));
                        }
                        if argc > f.first_typed {
                            site.adapt(
                                &mut stack[base + f.first_typed..],
                                (f.first_typed..argc).map(|i| (i, &f.params[i])),
                            );
                            Value::cast_many(
                                &mut stack[base + f.first_typed..],
                                f.params[f.first_typed..argc].iter(),
                                *pos,
                                undo,
                            )
                            .map_err(|err| {
                                if site.name.starts_with("operator ") {
                                    pos.error(format!(
                                        "right operand of {}: {}",
                                        site.name, err.message
                                    ))
                                } else {
                                    err
                                }
                            })?;
                        }
                        pc
                    };
                    if site.tail {
                        // A conversion bridge may need this frame's result
                        // check but never its locals. End leases independently
                        // of annotations, after evaluating all arguments.
                        cursors.truncate(frame.cursor_base);
                        stack.drain(frame.base..base);
                        base = frame.base;
                    }
                    // Attribute errors to the callee only after all argument
                    // checks have succeeded. Keep its module through return casts.
                    *active = module;
                    let next = Frame {
                        code: &f.code,
                        module,
                        source: module,
                        pc,
                        base,
                        cursor_base: cursors.len(),
                        result,
                        deferred_return,
                    };
                    let old = std::mem::replace(frame, next);
                    if !reuse_frame {
                        callers.push(old);
                    }
                }
                Op::Return(count) => {
                    let mut value = stack.pop().unwrap();
                    if !matches!(frame.result, Type::Dynamic) {
                        let (module, at) = frame.deferred_return.unwrap_or((frame.source, *pos));
                        *active = module;
                        value = value.cast(frame.result, at, undo)?;
                    }
                    if *count != 0 {
                        execution.leave(*count, self, active, out, undo)?;
                    }
                    execution.cursors.truncate(frame.cursor_base);
                    execution.stack.truncate(frame.base);
                    execution.stack.push(value);
                    *frame = callers.pop().unwrap();
                    *active = frame.source;
                }
            }
        }
        debug_assert!(
            callers.is_empty() && execution.stack.is_empty() && execution.cursors.is_empty()
        );
        Ok(None)
    }
}

impl Vm {
    fn prepare(
        &mut self,
        mut module: Module,
        staged: &HashMap<PathBuf, usize>,
        echo: bool,
        linked: Option<Classes>,
    ) -> ModuleResult<Prepared> {
        let dependency_id =
            |path: &Path| staged.get(path).or_else(|| self.loaded.get(path)).copied();
        let session_classes = module
            .path
            .is_none()
            .then_some(&self.modules[SESSION].classes);
        let session_contains =
            |name: &str| session_classes.is_some() && self.modules[SESSION].contains(name);
        let classes = match linked {
            Some(classes) => classes,
            None => {
                let previous = module
                    .path
                    .is_none()
                    .then_some(&self.modules[SESSION].loans.results);
                crate::recover::checked_link(&mut module, previous, false, |module| {
                    inheritance::link(module, session_classes, session_contains, |path| {
                        dependency_id(path).map(|id| &self.modules[id].classes)
                    })
                })?
            }
        };
        let Module {
            path,
            source,
            imports,
            exports,
            loans,
            trust: _,
            builtins,
            parents,
            components: _,
            mut forwards,
            interfaces: _,
            implements,
            hidden,
            shape: _,
            mut body,
        } = module;
        let mut namespace = Namespace::new(source);
        namespace.classes = classes;
        namespace.exports = exports;
        namespace.loans = loans;
        namespace.builtins = builtins;
        let mut globals = Globals::new();
        let session = path.is_none().then(|| &self.modules[SESSION]);
        let session_contains = |name: &str| session.is_some_and(|scope| scope.contains(name));
        let global_base = session.map_or(0, |_| self.globals[SESSION].len());
        let located = |e| ModuleError::new(&namespace.source, e);

        for (alias, pos) in &namespace.loans.aliases {
            if session_contains(alias) {
                return Err(located(pos.error(format!("'{alias}' is already defined"))));
            }
        }
        let mut lexical = HashMap::new();
        for (alias, source, original) in hidden {
            if source == path.as_deref().unwrap_or(Path::new("")) {
                lexical.insert(alias, original);
                continue;
            }
            let target = dependency_id(&source).expect("inherited binding belongs to a dependency");
            let dependency = &self.modules[target];
            if let Some(def) = dependency.structs.get(&original) {
                namespace.structs.insert(alias.clone(), Rc::clone(def));
            }
            namespace.imports.insert(alias, (target, original));
        }
        for import in imports {
            let target = staged
                .get(&import.target)
                .or_else(|| self.loaded.get(&import.target))
                .copied()
                .expect("module graph puts dependencies first");
            let dependency = &self.modules[target];
            for item in import.names {
                if session_contains(&item.name) {
                    return Err(located(
                        item.pos
                            .error(format!("'{}' is already defined", item.name)),
                    ));
                }
                if !dependency.exports.contains(&item.exported) {
                    return Err(located(item.pos.error(format!(
                        "module '{}' does not export '{}'",
                        dependency.source, item.exported
                    ))));
                }
                if let Some(def) = dependency.structs.get(&item.exported) {
                    item.check_struct_name().map_err(located)?;
                    namespace.structs.insert(item.name.clone(), Rc::clone(def));
                }
                namespace.imports.insert(item.name, (target, item.exported));
            }
        }
        for stmt in &body {
            if let Some(name) = stmt
                .kind
                .declared_names()
                .find(|name| session_contains(name))
            {
                return Err(located(stmt.kind.duplicate_name(name, stmt.pos)));
            }
        }

        let mut visible_structs = session.map_or_else(Structs::new, |scope| scope.structs.clone());
        visible_structs.extend(namespace.structs.clone());
        let structs = collect_structs(
            &body,
            &visible_structs,
            self.next_struct,
            &parents,
            &implements,
        )
        .map_err(located)?;
        self.next_struct += structs.len();
        if let Some(pos) = crate::unsigned::wide_literal(&body) {
            return Err(located(pos.error("integer literal outside i64 range")));
        }
        Resolver {
            existing: &visible_structs,
            pending: &structs,
        }
        .statements(&mut body)
        .map_err(located)?;
        namespace.structs.extend(structs);

        let mut visible_imports = session.map_or_else(Imports::new, |scope| scope.imports.clone());
        visible_imports.extend(namespace.imports.clone());
        let layouts = visible_structs
            .values()
            .chain(namespace.structs.values())
            .map(|def| (def.id, def.as_ref()))
            .collect();
        let owner = if session.is_some() {
            SESSION
        } else {
            self.modules.len()
        };
        let mut function_types: FunctionTypes = body
            .iter()
            .filter_map(|stmt| match &stmt.kind {
                Statement::Function(name, params, ..) => Some((
                    name.clone(),
                    params
                        .iter()
                        .map(|p| (p.name.clone(), p.ty.clone()))
                        .collect(),
                )),
                _ => None,
            })
            .collect();
        if let Some(scope) = session {
            for (name, slot) in &scope.functions {
                let function = &scope.bodies[*slot];
                function_types.insert(
                    name.clone(),
                    function
                        .names
                        .iter()
                        .cloned()
                        .zip(function.params.iter().cloned())
                        .collect(),
                );
            }
        }
        for (alias, (module, original)) in &visible_imports {
            let dependency = &self.modules[*module];
            if let Some(slot) = dependency.functions.get(original) {
                let function = &dependency.bodies[*slot];
                function_types.entry(alias.clone()).or_insert_with(|| {
                    function
                        .names
                        .iter()
                        .cloned()
                        .zip(function.params.iter().cloned())
                        .collect()
                });
            }
        }
        let mut init = Compiler::new(&visible_imports, &function_types, &layouts);
        let mut methods = HashMap::new();
        let mut declare = |name: String, ty, mutable| {
            let slot = global_base + globals.len();
            namespace.global_slots.insert(name.clone(), slot);
            globals.push(Binding {
                data_id: namespace.loans.results.data_id(&name),
                name,
                ty,
                mutable,
                value: None,
            });
            Op::DefineGlobal(slot)
        };
        for stmt in body {
            let pos = stmt.pos;
            match stmt.kind {
                Statement::StructDecl(name, _, crate::syntax::RecordDecl::Class) => {
                    methods.insert(
                        namespace.structs[&name].id,
                        Methods {
                            module: owner,
                            parent: parents
                                .get(&name)
                                .map(|_| namespace.structs[&name].ancestors[0]),
                            slots: forwards
                                .remove(&name)
                                .into_iter()
                                .flatten()
                                .map(|(method, field)| {
                                    let slot = namespace.structs[&name]
                                        .slot(&field)
                                        .expect("linked component field");
                                    (method, MethodTarget::Component(slot))
                                })
                                .collect(),
                        },
                    );
                }
                Statement::StructDecl(..) => {}
                Statement::Function(name, params, result, body) => {
                    let mut compiler = Compiler::new(&visible_imports, &function_types, &layouts);
                    compiler.result = result.clone();
                    if let Some((class, _)) = name.strip_prefix('#').and_then(|s| s.split_once('.'))
                    {
                        compiler.super_class = parents
                            .get(class)
                            .map(|_| namespace.structs[class].ancestors[0]);
                    }
                    let required = Param::required_count(&params);
                    let mut param_scope = Scope::with_params(
                        params[..required]
                            .iter()
                            .map(|p| (p.name.as_str(), p.ty.clone())),
                        0,
                    );
                    let patterned = params.iter().any(|p| p.pattern.is_some());
                    if patterned {
                        param_scope.reserve_pattern_names(&params);
                    }
                    if patterned && required < params.len() {
                        compiler.emit(pos, Op::DeferOptional(required));
                    }
                    for p in &params[..required] {
                        param_scope.initialize_param(&p.name);
                        if let Some(pattern) = &p.pattern {
                            compiler.destructure(&param_scope, pattern, &p.pattern_source());
                            for binding in &pattern.bindings {
                                param_scope.define(&binding.name, Type::Dynamic, true);
                            }
                        }
                    }
                    for p in &params[required..] {
                        param_scope.reserve_param(&p.name, p.ty.clone());
                    }
                    let mut default_entries = Vec::with_capacity(params.len() - required);
                    for (slot, p) in params.iter().enumerate().skip(required) {
                        let default = p.default.as_ref().unwrap();
                        let entry = compiler.emit(default.pos, Op::Default(slot, 0));
                        default_entries.push(entry);
                        if let Some(source) = &p.default_source {
                            let id = dependency_id(source).expect("linked parent module");
                            compiler.emit(default.pos, Op::Source(id));
                        }
                        // Each default leaves its value at the next parameter slot.
                        compiler.expr_contextual(&param_scope, default, &p.ty, false);
                        if p.ty != Type::Dynamic {
                            compiler.emit(default.pos, Op::Cast(p.ty.clone()));
                        }
                        if p.default_source.is_some() {
                            compiler.emit(default.pos, Op::Source(owner));
                        }
                        compiler.patch(entry);
                        param_scope.initialize_param(&p.name);
                    }
                    let body_entry = compiler.code.len();
                    let mut scope = Scope::new(Some(&param_scope), &body);
                    for inner in &body {
                        compiler.statement(&mut scope, inner).map_err(located)?;
                    }
                    if result == Type::Dynamic {
                        compiler.emit(pos, Op::Push(Value::Null));
                        compiler.emit(pos, Op::Return(compiler.pending));
                    }
                    let slot = session.map_or(0, |s| s.bodies.len()) + namespace.bodies.len();
                    // Methods share function bodies but are never free functions
                    // or module exports. The receiver determines the method table.
                    if let Some((class, method)) =
                        name.strip_prefix('#').and_then(|s| s.split_once('.'))
                    {
                        let id = namespace.structs[class].id;
                        methods
                            .get_mut(&id)
                            .expect("class precedes its methods")
                            .slots
                            .insert(method.to_owned(), MethodTarget::Body(slot));
                    } else {
                        namespace.functions.insert(name, slot);
                    }
                    let first_typed = params.iter().take_while(|p| p.ty == Type::Dynamic).count();
                    let rest = params.last().is_some_and(|p| p.rest);
                    let (names, params) = params
                        .into_iter()
                        .map(|p| (if p.rest { p.label().to_owned() } else { p.name }, p.ty))
                        .unzip();
                    namespace.bodies.push(Function {
                        rest,
                        names,
                        first_typed,
                        patterned,
                        params,
                        result,
                        code: compiler.code,
                        default_entries,
                        body_entry,
                    });
                }
                Statement::Define(p, mutable, expr) => {
                    init.expr_contextual(&Scope::default(), &expr, &p.ty, false);
                    init.emit(pos, declare(p.name, p.ty, mutable));
                }
                Statement::DefinePattern(pattern, mutable, rhs) => {
                    init.destructure(&Scope::default(), &pattern, &rhs);
                    // Reads ran in source order. Pop the resulting values into
                    // their untyped global slots; the RHS itself is not a binding.
                    for binding in pattern.bindings.into_iter().rev() {
                        // A discard has no global lifetime or REPL name.
                        let op =
                            if pattern.fallible.is_some() && binding.name.starts_with("#discard") {
                                Op::Discard
                            } else {
                                declare(binding.name, Type::Dynamic, mutable)
                            };
                        init.emit(binding.pos, op);
                    }
                }
                Statement::Evaluate(expr) if echo => {
                    let statement_only = matches!(&expr.kind, Expression::Call(name, _)
                        if visible_imports.get(name).is_some_and(|(id, original)|
                            self.modules[*id].builtin(original) == Some(Builtin::SetExitCode)));
                    init.expr(&Scope::default(), &expr, false);
                    init.emit(
                        pos,
                        if statement_only {
                            Op::Discard
                        } else {
                            Op::Print(1)
                        },
                    );
                }
                _ => init
                    .statement(&mut Scope::default(), &stmt)
                    .map_err(located)?,
            }
        }
        if let Some((pos, _)) = init.code.last() {
            init.leave(*pos, 0);
        }
        // Dependencies are already staged, and all local declarations (including
        // forward references) now have stable slots. Do not resolve missing names
        // or diagnose wrong arity here: calls in untaken branches must stay lazy.
        let stable_slots = session.map_or(&namespace.global_slots, |s| &s.global_slots);
        for (pos, op) in init
            .code
            .iter_mut()
            .chain(namespace.bodies.iter_mut().flat_map(|f| &mut f.code))
        {
            // Only now, after lexical slot resolution, is it safe to restore
            // the original spelling of a global shadowed by a child parameter.
            if !lexical.is_empty() {
                let binding = match op {
                    Op::Global(site) => Some(&mut site.name),
                    Op::Call(site) => Some(&mut site.name),
                    _ => None,
                };
                if let Some(name) = binding
                    && let Some(original) = lexical.get(name)
                {
                    name.clone_from(original);
                }
            }
            match op {
                Op::MethodCall(method) => {
                    let Some(parent) = method.parent else {
                        continue;
                    };
                    let site = &mut method.call;
                    // Bind lexically, not from the dynamic receiver: an inherited
                    // override must not redispatch super back to itself.
                    let table = |id| methods.get(&id).or_else(|| self.methods.get(&id));
                    let target = table(parent)
                        .and_then(|t| t.find(&site.name, table))
                        .ok_or_else(|| {
                            located(pos.error(format!("unknown parent method '{}'", site.name)))
                        })?;
                    if let (module, MethodTarget::Body(slot)) = target {
                        site.target = Some((module, slot));
                    }
                }
                Op::Call(site) => {
                    if namespace
                        .structs
                        .get(&site.name)
                        .or_else(|| visible_structs.get(&site.name))
                        .is_some_and(|def| def.is_interface)
                    {
                        return Err(located(
                            pos.error(format!("cannot construct interface '{}'", site.name)),
                        ));
                    }
                    site.target = if let Some((id, original)) = visible_imports.get(&site.name) {
                        if let Some(f) = self.modules[*id].builtin(original) {
                            if site.spread {
                                return Err(located(
                                    pos.error("argument spread requires a user function"),
                                ));
                            }
                            *op = Op::Builtin(f, site.argc, site.named.is_some());
                            continue;
                        }
                        self.modules[*id]
                            .functions
                            .get(original)
                            .map(|&slot| (*id, slot))
                    } else {
                        namespace
                            .functions
                            .get(&site.name)
                            .or_else(|| session?.functions.get(&site.name))
                            .map(|&slot| (owner, slot))
                    };
                }
                // A failed REPL line can keep a function but discard its new
                // globals. Only link committed names or permanent file slots.
                Op::UncheckedResult(site, _) => site.warned.set(self.json),
                Op::Global(site) => {
                    let name = &site.name;
                    let (id, slot) = match visible_imports.get(name) {
                        Some((id, original)) => (*id, self.modules[*id].global_slots.get(original)),
                        None => (owner, stable_slots.get(name)),
                    };
                    if let Some(&slot) = slot {
                        *op = Op::GlobalSlot(id, slot);
                    } else {
                        site.data_id = namespace.loans.results.data_id(name);
                        site.warned.set(self.json);
                    }
                }
                Op::SetGlobal(name) => {
                    if let Some(&slot) = stable_slots.get(name) {
                        *op = Op::SetGlobalSlot(slot);
                    }
                }
                Op::JumpUnlessU64(place, _) => {
                    if let Place::Global(name) = &**place
                        && let Some(&slot) = stable_slots.get(name)
                    {
                        **place = Place::GlobalSlot(slot);
                    }
                }
                _ => {}
            }
        }
        Ok(Prepared {
            init: init.code,
            namespace,
            methods,
            globals,
        })
    }

    pub fn execute_graph(
        &mut self,
        graph: ModuleGraph,
        echo: bool,
        out: &mut impl Write,
    ) -> ModuleResult<()> {
        self.process_graph(graph, echo, Some(out), None)
    }

    // Checking uses a fresh VM for the ordinary front-end validations, but
    // never enters a module initializer or the execution loop.
    pub(crate) fn process_graph(
        &mut self,
        mut graph: ModuleGraph,
        echo: bool,
        out: Option<&mut impl Write>,
        mut safety: Option<&mut crate::safety::Analysis>,
    ) -> ModuleResult<()> {
        let mut linked = if let Some(pass) = &mut safety {
            // The checked CLI paths always start with a fresh file VM.
            let classes = inheritance::link_all(&mut graph)?;
            pass.analyze(&graph)?;
            Some(classes.into_iter())
        } else {
            None
        };
        // Link and compile every new module and the entry before running any
        // initializer. Nothing staged is visible to the session on failure.
        let start = self.modules.len();
        let mut staged = HashMap::new();
        let mut files = Vec::new();
        let mut session = None;
        let count = graph.modules.len();
        for (i, module) in graph.modules.into_iter().enumerate() {
            let path = module.path.clone();
            let has_imports = !module.imports.is_empty();
            let prepared = match self.prepare(
                module,
                &staged,
                echo && i + 1 == count,
                linked.as_mut().and_then(Iterator::next),
            ) {
                Ok(prepared) => prepared,
                Err(err) => {
                    self.truncate_modules(start);
                    return Err(err);
                }
            };
            // Standard modules and code from .proto files are not the user's.
            let own = path
                .as_ref()
                .is_some_and(|p| p.is_absolute() && p.extension().is_none_or(|ext| ext != "proto"));
            if own
                && out.is_none()
                && let Some(pass) = &mut safety
            {
                pass.warnings.extend(self.mistakes(&prepared));
            }
            if let Some(path) = path {
                staged.insert(path.clone(), self.modules.len());
                files.push((path, prepared.init));
                self.methods.extend(prepared.methods);
                self.modules.push(prepared.namespace);
                self.globals.push(prepared.globals);
            } else {
                session = Some((prepared, has_imports));
            }
        }
        let Some(out) = out else {
            self.truncate_modules(start);
            return Ok(());
        };
        for (id, (path, init)) in (start..).zip(files) {
            // Keep completed dependencies, but not the failed module or
            // any of the not-yet-initialized modules after it.
            self.run(id, &init, out, |vm| vm.truncate_modules(id))?;
            self.loaded.insert(path, id);
        }
        if let Some((entry, has_imports)) = session {
            self.execute_session(entry, has_imports, out)?;
        }
        Ok(())
    }

    /// Check a graph with dependencies kept prepared from earlier checks.
    /// Preparing depends only on the modules before, so a prefix whose
    /// identities match is kept and the rest is prepared again. The entry
    /// (last) is never kept.
    pub(crate) fn check_warm(
        warm: &mut Warm,
        mut graph: ModuleGraph,
        ids: &[Option<u64>],
        pass: &mut crate::safety::Analysis,
    ) -> ModuleResult<()> {
        let keep = warm
            .ids
            .iter()
            .zip(ids)
            .take_while(|((id, _), current)| Some(*id) == **current)
            .count();
        let classes = inheritance::link_all(&mut graph)?;
        pass.analyze(&graph)?;
        // Only now drop what changed: a failed analysis keeps everything.
        let vm = &mut warm.vm;
        if let Some(&(_, next)) = warm.ids.get(keep) {
            vm.next_struct = next;
        }
        warm.ids.truncate(keep);
        vm.truncate_modules(1 + keep);
        let mut staged = HashMap::new();
        let count = graph.modules.len();
        // The struct counter after the last dependency that stays prepared.
        let mut last = None;
        for (i, (module, classes)) in graph.modules.into_iter().zip(classes).enumerate() {
            let path = module.path.clone();
            if i < keep {
                staged.insert(path.expect("kept dependencies have paths"), 1 + i);
                continue;
            }
            let next = vm.next_struct;
            let prepared = match vm.prepare(module, &staged, false, Some(classes)) {
                Ok(prepared) => prepared,
                Err(err) => {
                    vm.next_struct = last.unwrap_or(next);
                    vm.truncate_modules(1 + warm.ids.len());
                    return Err(err);
                }
            };
            // Dependencies can stay prepared, so only the entry has warnings.
            if i + 1 == count {
                pass.warnings = vm.mistakes(&prepared);
            }
            if let Some(path) = path {
                staged.insert(path, vm.modules.len());
            }
            vm.methods.extend(prepared.methods);
            vm.modules.push(prepared.namespace);
            vm.globals.push(prepared.globals);
            match ids.get(i) {
                Some(&Some(id)) if last.is_none() && i + 1 < count => warm.ids.push((id, next)),
                _ => {
                    last.get_or_insert(next);
                }
            }
        }
        if let Some(next) = last {
            vm.next_struct = next;
        }
        // Only identified dependencies stay prepared.
        vm.truncate_modules(1 + warm.ids.len());
        Ok(())
    }

    fn truncate_modules(&mut self, len: usize) {
        self.methods.retain(|_, table| table.module < len);
        self.modules.truncate(len);
        self.globals.truncate(len);
    }

    fn execute_session(
        &mut self,
        entry: Prepared,
        has_imports: bool,
        out: &mut impl Write,
    ) -> ModuleResult<()> {
        let Prepared {
            namespace,
            methods,
            globals,
            init,
        } = entry;
        // For a submission with imports, keep track of its new names so even
        // an error in the entry's own code cannot leave partial declarations.
        let rollback: Vec<_> = if !has_imports {
            Vec::new()
        } else {
            namespace
                .imports
                .keys()
                .chain(namespace.structs.keys())
                .chain(namespace.functions.keys())
                .cloned()
                .collect()
        };
        let staged_methods: Vec<_> = if has_imports {
            methods.keys().copied().collect()
        } else {
            Vec::new()
        };
        self.methods.extend(methods);
        let scope = &mut self.modules[SESSION];
        scope.source = namespace.source;
        scope.imports.extend(namespace.imports);
        let previous_functions = scope.bodies.len();
        scope.functions.extend(namespace.functions);
        scope.bodies.extend(namespace.bodies);
        scope.structs.extend(namespace.structs);
        scope.classes.extend(namespace.classes);
        let previous_globals = self.globals[SESSION].len();
        scope.global_slots.extend(namespace.global_slots);
        self.globals[SESSION].extend(globals);
        let result = self.run(SESSION, &init, out, |vm| {
            let scope = &mut vm.modules[SESSION];
            let globals = &mut vm.globals[SESSION];
            if has_imports {
                for id in staged_methods {
                    vm.methods.remove(&id);
                }
                scope.bodies.truncate(previous_functions);
                globals.truncate(previous_globals);
            }
            for name in rollback {
                scope.imports.remove(&name);
                scope.functions.remove(&name);
                scope.structs.remove(&name);
                scope.classes.remove(&name);
            }
            // Definitions run in slot order, so any uninitialized declarations
            // form a suffix. Never move a previously committed slot.
            while globals.last().is_some_and(|b| b.value.is_none()) {
                globals.pop();
            }
            scope.global_slots.retain(|_, slot| *slot < globals.len());
        });
        // Match runtime declaration visibility: an import transaction rolls
        // back its entire namespace; a plain submission keeps its functions
        // even if a later statement fails. Keep their summaries in lockstep.
        if result.is_ok() || !has_imports {
            let scope = &mut self.modules[SESSION];
            scope.loans.extend(namespace.loans);
            if result.is_err() {
                // Unexecuted declarations lost their slots. Keep the next
                // pair ID unique for functions that survived this submission.
                scope
                    .loans
                    .results
                    .retain_bound(|n| scope.global_slots.contains_key(n));
            }
        }
        result
    }

    pub(crate) fn parse_submission(&self, source: &str) -> Result<Program> {
        crate::syntax::parse_submission(source, &self.collections)
    }

    pub fn execute_submission(
        &mut self,
        mut program: Program,
        source: &str,
        base: &Path,
        echo: bool,
        out: &mut impl Write,
    ) -> ModuleResult<()> {
        let aliases = std::mem::take(&mut program.collection_aliases);
        let session = &self.modules[SESSION];
        for (name, _, pos) in &aliases {
            if session.contains(name) {
                return Err(ModuleError::new(
                    source,
                    pos.error(format!("'{name}' is already defined")),
                ));
            }
        }
        // A later REPL submission can reuse a previously linked concrete
        // collection. Reimporting it would redefine its nominal type.
        program.imports.retain(|decl| {
            decl.collection.is_none() || !session.imports.contains_key(&decl.names[0].name)
        });
        let graph = ModuleGraph::from_program(
            program,
            source,
            base,
            Some(&self.modules[SESSION].loans),
            |path| self.loaded.get(path).map(|&id| &self.modules[id].loans),
        )?;
        self.execute_graph(graph, echo, out)?;
        self.collections
            .extend(aliases.into_iter().map(|(name, family, _)| (name, family)));
        Ok(())
    }

    pub fn eval(&mut self, source: &str, echo: bool, out: &mut impl Write) -> ModuleResult<()> {
        let program = self
            .parse_submission(source)
            .map_err(|e| ModuleError::new("<eval>", e))?;
        let base = if program.imports.is_empty() {
            PathBuf::new()
        } else {
            std::env::current_dir().map_err(|e| ModuleError::at_start("<eval>", e.to_string()))?
        };
        self.execute_submission(program, "<eval>", &base, echo, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::tests::Fixture;

    fn submit(vm: &mut Vm, fixture: &Fixture, source: &str, out: &mut Vec<u8>) -> ModuleResult<()> {
        let program = vm
            .parse_submission(source)
            .map_err(|e| ModuleError::new("<repl>", e))?;
        vm.execute_submission(program, "<repl>", &fixture.0, true, out)
    }

    #[test]
    fn polymorphic_method_cache_projects_each_receiver_and_handles_eviction() {
        let mut vm = Vm::default();
        let src = r#"
class Counter(n:i32) { add(x:i32) { n+=x; return n } }
class A(...Counter(10))
class B(...A)
class C:B
class D:C { override add(x)=>super.add(x)+100 }
class E(...D)
const a=A()
const second=A()
let items=[a,second,B(),C(),D(),E(),Counter(10),a]
fn apply(o) => o.add(x:1)
for pass in 0..3 { for item in items { print(apply(item)) } }
"#;
        assert_eq!(
            run(&mut vm, src).unwrap(),
            "11\n11\n11\n11\n111\n111\n11\n12\n13\n12\n12\n12\n112\n112\n12\n14\n15\n13\n13\n13\n113\n113\n13\n16\n"
        );
    }

    #[test]
    fn warmed_methods_cannot_reuse_rolled_back_session_bodies() {
        let dir = Fixture::new();
        dir.write("dep.jx", "export const marker=1");
        let mut vm = Vm::default();
        let mut out = Vec::new();
        let mut line = |s| submit(&mut vm, &dir, s, &mut out);
        line("let saved=0; fn read(obj)=>obj.get(x:2)").unwrap();
        let err = line(
            "import {marker} from './dep'; class Temp { get(x)=>x+3 }; \
             saved=Temp(); print(read(saved),read(saved)); missing()",
        )
        .unwrap_err();
        assert!(err.error.message.contains("unknown function 'missing'"));
        line("class Temp { get(y=1,x=4)=>x+y+100 }").unwrap();
        let err = line("print(read(saved))").unwrap_err();
        assert!(
            err.error
                .message
                .contains("method 'get' does not accept named arguments"),
            "{err}"
        );
        line("print(read(Temp()))").unwrap();
        assert_eq!(out, b"5 5\n103\n");
    }

    #[test]
    fn cached_named_slots_recheck_labels_required_prefix_and_parameter_types() {
        let mut vm = Vm::default();
        let output = run(
            &mut vm,
            r#"
class A { get(x:i32,y:i32=1)=>10*x+y }
class B { get(y:i32=3,x:i32=7)=>10*x+y }
class C { get(x:i32,y:i32)=>10*x+y }
class D { get(x:string, y:i32=2)=>y }
class E { get(z:i32)=>z }
fn call(o)=>o.get(x:4)
print(call(A()),call(B()),call(A()))
"#,
        )
        .unwrap();
        assert_eq!(output, "41 43 41\n");
        for (source, message) in [
            ("call(C())", "missing required argument 'y'"),
            ("call(D())", "expected string"),
            ("call(E())", "unknown argument 'x'"),
        ] {
            let err = run(&mut vm, source).unwrap_err();
            assert!(err.message.contains(message), "{err:?}");
        }
    }

    #[test]
    fn local_field_slots_preserve_casts_old_values_and_dynamic_lookups() {
        let mut vm = Vm::default();
        let output = run(
            &mut vm,
            r#"
class Base(n:i32,rows:i32[]=[])
class Child(s:string):Base
const child=Child(4,"v")
fn mutate(x:Base):i32 { x.n=100;return 3 }
fn update(x:Base) {x.n+=mutate(x);return x.n}
fn assign(x:Base,n) { x.n=n }
fn save(x:Base,r) {x.rows=r}
fn prop(x)=>x.n
fn bad(a=b.n,b:Base=child)=>a
print(update(child),child.n,prop({n:"ok"}),prop({}),prop(child))
let row=[]
save(child,row)
print(row.push(7),child.rows)
"#,
        )
        .unwrap();
        assert_eq!(output, "7 7 ok null 7\n1 [7]\n");
        let ns = &vm.modules[SESSION];
        let ops = &ns.bodies[ns.functions["update"]].code;
        assert!(ops.iter().any(|(_, op)| matches!(op, Op::LocalField(0, 0))));
        assert!(
            ops.iter()
                .any(|(_, op)| matches!(op, Op::AssignLocalField(0, 0)))
        );
        for (src, message) in [
            ("assign(child,false)", "expected an in-range i32"),
            ("row.push(false)", "expected an in-range i32"),
            ("bad()", "before initialization"),
        ] {
            let err = run(&mut vm, src).unwrap_err();
            assert!(err.message.contains(message), "{err:?}");
        }
        assert_eq!(
            run(&mut vm, "print(child.n,child.rows)").unwrap(),
            "7 [7]\n"
        );
    }

    #[test]
    fn closure_cell_survives_the_factory_and_drops_with_the_last_alias() {
        let mut vm = Vm::default();
        run(
            &mut vm,
            r#"
interface Step { call(n:i32):i32 }
fn counter(start:i32):Step {
    return fn Step(n) { start+=n; return start }
}
let first=counter(10)
let alias=first
"#,
        )
        .unwrap();
        let (environment, cell) = {
            let index = vm.modules[SESSION].global_slots["first"];
            let callback = vm.globals[SESSION][index].value.as_ref().unwrap();
            let Value::Object(env) = callback else {
                panic!("expected closure")
            };
            let Value::Object(slot) = callback.field_at(0) else {
                panic!("expected capture")
            };
            (Rc::downgrade(env), Rc::downgrade(&slot))
        };
        assert_eq!(
            run(&mut vm, "first=0; print(alias.call(2))").unwrap(),
            "12\n"
        );
        assert!(environment.upgrade().is_some() && cell.upgrade().is_some());
        run(&mut vm, "alias=0").unwrap();
        assert!(environment.upgrade().is_none() && cell.upgrade().is_none());
    }

    #[test]
    fn repl_destructuring_only_publishes_user_declarations() {
        let mut vm = Vm::default();
        let mut out = Vec::new();
        vm.eval("let [a,b] = [1,2];", true, &mut out).unwrap();
        vm.eval("[a,b] = [b,a];", true, &mut out).unwrap();
        assert!(vm.eval("const [c,d] = [3];", true, &mut out).is_err());
        let globals = &vm.globals[SESSION];
        assert_eq!(globals.len(), 2);
        let slots = &vm.modules[SESSION].global_slots;
        assert!(slots.contains_key("a") && slots.contains_key("b"));
        assert!(out.is_empty());
    }

    #[test]
    fn diamond_initializes_once_in_source_import_order() {
        let fixture = Fixture::new();
        fixture.write(
            "common.jx",
            r#"
            print('common');
            export let n = 0;
            export fn inc() { n += 1; return n; }
        "#,
        );
        fixture.write(
            "a.jx",
            r#"
            import {inc} from './common'; print('a');
            export fn a() { return inc(); }
        "#,
        );
        fixture.write(
            "sub/b.jx",
            r#"
            import {inc} from '../sub/../common.jx'; print('b');
            export fn b() { return inc(); }
        "#,
        );
        let entry = fixture.write(
            "main.jx",
            r#"
            import {a} from './a'; import {b} from './sub/b';
            import {n} from './common.jx';
            print(n, a(), n, b(), n);
        "#,
        );
        let graph = ModuleGraph::from_file(&entry).unwrap();
        assert_eq!(graph.modules.len(), 4);
        let mut out = Vec::new();
        Vm::default().execute_graph(graph, false, &mut out).unwrap();
        assert_eq!(out, b"common\na\nb\n0 1 1 2 2\n");
    }

    #[test]
    fn imported_values_are_live_and_only_the_binding_is_read_only() {
        let fixture = Fixture::new();
        fixture.write(
            "counter.jx",
            r#"
            export struct Point { x: i32 }
            export let count: i32 = 0;
            export const point: Point = Point {x: 4};
            let step = 2;
            export function bump(p: Point): i32 { count += step; return count + p.x; }
        "#,
        );
        let mut vm = Vm::default();
        let mut out = Vec::new();
        submit(
            &mut vm,
            &fixture,
            r#"
            import {Point, count, point, bump} from './counter';
            let step = 100;
            const alias: Point = point;
            alias.x += 1;
            print(count, bump(Point {x: 3}), count, bump(point), count);
            { let count = 7; count += 1; print(count); }
        "#,
            &mut out,
        )
        .unwrap();
        assert_eq!(out, b"0 5 2 9 4\n8\n");
        out.clear();
        for source in ["count = 9;", "count += 9;", "fn write() { count = 9; }"] {
            let err = submit(&mut vm, &fixture, source, &mut out).unwrap_err();
            assert_eq!(
                err.error.message,
                "cannot assign to read-only import 'count'"
            );
            assert_eq!(err.source, "<repl>");
        }
        submit(&mut vm, &fixture, "print(count, point.x, step);", &mut out).unwrap();
        assert_eq!(out, b"4 5 100\n");
    }

    #[test]
    fn cross_module_frames_report_the_defining_source() {
        let fixture = Fixture::new();
        let bad = fixture.write("bad.jx", "export function die() {\n  return missing;\n}");
        fixture.write(
            "proxy.jx",
            "import {die} from './bad'; export function call() { return die(); }",
        );
        let entry = fixture.write("main.jx", "import {call} from './proxy'; print(call());");
        let mut out = Vec::new();
        let err = Vm::default()
            .execute_graph(ModuleGraph::from_file(&entry).unwrap(), false, &mut out)
            .unwrap_err();
        assert_eq!(
            err.source,
            bad.canonicalize().unwrap().display().to_string()
        );
        assert_eq!(err.error.pos.to_string(), "2:10");
        assert_eq!(err.error.message, "unknown variable 'missing'");
    }

    #[test]
    fn cached_worker_helpers_keep_their_private_callees_after_file_replacement() {
        let dir = Fixture::new();
        dir.write(
            "lib.jx",
            "print('loaded'); export fn adjust(x:i32):i32=>hidden(x)+1\nfn hidden(x:i32):i32=>x+7",
        );
        let mut vm = Vm::default();
        let mut out = Vec::new();
        let mut line = |s| submit(&mut vm, &dir, s, &mut out);
        line("import {adjust} from './lib'").unwrap();
        dir.write("lib.jx", "export fn adjust(x:i32):i32=>x-99");
        line("import {adjust as again} from './lib.jx'").unwrap();
        line("import {slot,submit,startMap,resultBuffer} from 'std.task'").unwrap();
        line("import {buffer,borrowRead,read} from 'std.resource'").unwrap();
        line("fn hidden(x:i32):i32=>x+100").unwrap();
        line("fn both(x:i32):i32{const y=adjust(x);return again(y)}").unwrap();
        line("const q=slot();const t=submit(q,buffer(1))").unwrap();
        line("parallel { const w=startMap(q,both); print(both(0),read(borrowRead(resultBuffer(w)),0)) }").unwrap();
        assert_eq!(out, b"loaded\n16 16\n");
    }

    #[test]
    fn cached_borrow_effects_match_initialized_code_even_after_file_replacement() {
        let dir = Fixture::new();
        dir.write(
            "lib.jx",
            "print('loaded')\nexport fn at(a)=>&a[0]\nexport fn bump(p){raw p[0]++;}",
        );
        let mut vm = Vm::default();
        let mut out = Vec::new();
        let mut line = |s| submit(&mut vm, &dir, s, &mut out);
        line("import {at} from './lib'").unwrap();
        dir.write(
            "lib.jx",
            "export fn at(a)=>&a[1]\nexport fn bump(p)=>raw p[0]",
        );
        line("import {at as first,bump} from './lib.jx'").unwrap();
        let err = line("{const a:i32[]=[1,2];const p=first(a);print(a[0]);bump(p);}").unwrap_err();
        assert!(err.error.message.contains("borrow conflict"));
        line("{const a:i32[]=[1,2];const p=first(a);bump(p);print(a);}").unwrap();
        assert_eq!(out, b"loaded\n[2, 2]\n");
    }

    #[test]
    fn repl_caches_successes_and_does_not_publish_failed_imports() {
        let fixture = Fixture::new();
        fixture.write(
            "good.jx",
            "print('init'); 42; export let n = 3; export const extra = 4; const private = 9;",
        );
        let bad = fixture.write("bad.jx", "export let failure = 1; missing();");
        let mut vm = Vm::default();
        let mut out = Vec::new();
        let err = submit(
            &mut vm,
            &fixture,
            "import {n, private} from './good';",
            &mut out,
        )
        .unwrap_err();
        assert!(err.error.message.contains("does not export 'private'"));
        assert!(out.is_empty());
        assert!(submit(&mut vm, &fixture, "n", &mut out).is_err());

        let err = submit(
            &mut vm,
            &fixture,
            "import {n} from './good'; import {failure} from './bad';",
            &mut out,
        )
        .unwrap_err();
        assert_eq!(
            err.source,
            bad.canonicalize().unwrap().display().to_string()
        );
        assert!(submit(&mut vm, &fixture, "n", &mut out).is_err());
        assert!(submit(&mut vm, &fixture, "failure", &mut out).is_err());
        assert_eq!(out, b"init\n"); // No echo from the dependency's bare expression.

        fixture.write("good.jx", "not valid source;"); // No hot reload.
        fixture.write("bad.jx", "export const failure = 8;"); // Failed init is not cached.
        assert!(
            submit(
                &mut vm,
                &fixture,
                "import {n} from './good.jx'; let temp = 10; missing();",
                &mut out
            )
            .is_err()
        );
        assert!(submit(&mut vm, &fixture, "temp", &mut out).is_err());
        submit(&mut vm, &fixture, "import {n, extra} from './good'; import {failure} from './bad'; print(n, extra, failure);", &mut out).unwrap();
        assert_eq!(out, b"init\n3 4 8\n");
    }

    #[test]
    fn failed_repl_globals_do_not_alias_reused_slots_or_late_imports() {
        let fixture = Fixture::new();
        fixture.write(
            "dep.jx",
            "export let value = 41; export fn inc() { value++; return value; }",
        );
        let mut vm = Vm::default();
        let mut out = Vec::new();
        let mut line = |s| submit(&mut vm, &fixture, s, &mut out);
        line("let stable = 1").unwrap();
        let err = line(
            "fn read() => late + stable\nfn write() { late = 0; }\n\
                        let [a,b] = [2,3]; let late = read(); let never = 0",
        )
        .unwrap_err();
        assert_eq!(
            err.error.message,
            "cannot access 'late' before initialization"
        );
        line("let reused = 99; let never = 4; stable++").unwrap();
        assert_eq!(
            line("read()").unwrap_err().error.message,
            "unknown variable 'late'"
        );
        line("import {value as late} from './dep'; let temp = 7; missing()").unwrap_err();
        assert_eq!(
            line("write()").unwrap_err().error.message,
            "unknown variable 'late'"
        );
        line("import {value as late, inc} from './dep'; let temp = 8").unwrap();
        line("fn linked() => late + stable\nprint(read(), inc(), linked(), a, b, reused, never, temp)").unwrap();
        assert_eq!(
            line("write()").unwrap_err().error.message,
            "cannot assign to read-only import 'late'"
        );
        assert_eq!(out, b"43 42 44 2 3 99 4 8\n");
    }

    #[test]
    fn linked_slots_and_call_boundaries_report_the_correct_module() {
        let fixture = Fixture::new();
        let dep = fixture.write("dep.jx", "export fn check(a, n: i32): i32 { return a; }");
        let mut vm = Vm::default();
        let mut out = Vec::new();
        for (code, message, in_dep) in [
            ("check(1, false)", "expected an in-range i32 integer", false),
            ("check(false, 1)", "expected an in-range i32 integer", true),
            (
                "check(1, 1); print(late); let late = 1",
                "cannot access 'late' before initialization",
                false,
            ),
            (
                "late = 1; let late = 2",
                "cannot access 'late' before initialization",
                false,
            ),
            ("const x = 1; x = 2", "cannot assign to const 'x'", false),
        ] {
            let entry = fixture.write(
                "entry.jx",
                &format!("import {{check}} from './dep'; {code}"),
            );
            let err = vm
                .execute_graph(ModuleGraph::from_file(&entry).unwrap(), false, &mut out)
                .unwrap_err();
            assert_eq!(err.error.message, message);
            let source = if in_dep { &dep } else { &entry };
            assert_eq!(
                err.source,
                source.canonicalize().unwrap().display().to_string()
            );
        }
    }

    #[test]
    fn linked_calls_survive_session_growth_and_failed_imports_do_not_pin_late_names() {
        let fixture = Fixture::new();
        fixture.write("a.jx", "export fn f(n = 2) => 10 + n");
        fixture.write("b.jx", "export fn f(n = 3) => 20 + n");
        let mut vm = Vm::default();
        let mut out = Vec::new();
        let mut run = |s| submit(&mut vm, &fixture, s, &mut out);
        run("fn late() => alias()\nfn first() => 1\nfn show() => String(42)").unwrap();
        run("print(show())").unwrap();
        let err = run("import {f as alias} from './a'; fn temp() => alias(); print(late(), temp()); missing()").unwrap_err();
        assert_eq!(err.error.message, "unknown function 'missing'");
        let err = run("late()").unwrap_err();
        assert_eq!(err.error.message, "unknown function 'alias'");
        run(
            "import {f as alias} from './b'; fn temp() => first() + alias(); fn String(n) => n + 1",
        )
        .unwrap();
        run("fn next() => temp() + 1\nprint(late(), temp(), next(), show())").unwrap();
        let err = run("alias(1, 2)").unwrap_err();
        assert_eq!(err.error.message, "'alias' expects 0 to 1 arguments, got 2");
        // A failure with no imports keeps completed declarations, including functions.
        run("fn kept() => next(); missing()").unwrap_err();
        run("print(kept())").unwrap();
        assert_eq!(out, b"42\n12 12\n23 24 25 43\n25\n");
    }

    #[test]
    fn local_unary_operators_keep_checks_and_lazy_operands() {
        let mut vm = Vm::default();
        let got = run(
            &mut vm,
            "fn neg(x)=>-x\nfn invert(x)=>~x\nfn flip(x)=>!x\n\
             fn lazy(a=false ? !b : true,b=false)=>a\n\
             print(neg(2),neg(1.5),invert(0),flip(true),lazy())",
        )
        .unwrap();
        assert_eq!(got, "-2 -1.5 -1 false true\n");
        for (call, at, message) in [
            ("neg(-2147483648)", "1:12", "i32 overflow"),
            (
                "invert(true)",
                "2:15",
                "bitwise operators require integer operands",
            ),
            ("flip(0)", "3:13", "expected bool"),
        ] {
            let err = run(&mut vm, call).unwrap_err();
            assert_eq!(err.pos.to_string(), at);
            assert_eq!(err.message, message);
        }
    }

    #[test]
    fn fused_local_operations_preserve_dynamic_types_lazy_branches_and_positions() {
        let mut vm = Vm::default();
        let mut out = Vec::new();
        vm.eval(
            "fn combine(x, y) => x + y\nfn step(x) => x + 1\n\
             fn select(ok, x, y) => (ok ? x : y) + 1\n\
             fn scale(x, y) => x / y\nfn same(x, y) => x == y\n\
             fn lazy(a = false ? b + 1 : 9, b = 0) => a\n\
             let list = [1]; print(combine('a', 'b'), combine(1.5, 2), step(0.25), scale(3, 2));\n\
             print(same(list, list), same(list, [1]), same(1, 1.0), lazy());\n\
             print(select(true, 2, 2147483647), select(false, 2147483647, 3))",
            false,
            &mut out,
        )
        .unwrap();
        assert_eq!(out, b"ab 3.5 1.25 1.5\ntrue false true 9\n3 4\n");
        for (call, message) in [
            ("step(2147483647)", "i32 overflow"),
            (
                "step('s')",
                "string concatenation requires two strings; use String(value)",
            ),
        ] {
            let err = vm.eval(call, false, &mut out).unwrap_err().error;
            assert_eq!(err.pos.to_string(), "2:17");
            assert_eq!(err.message, message);
        }
    }

    #[test]
    fn failed_module_init_restores_cached_array_constraints_without_reusing_struct_ids() {
        let fixture = Fixture::new();
        fixture.write(
            "shared.jx",
            "export const cache = []; export let escaped = 0;
             export fn remember(value) { if (escaped == 0) { escaped = value; } }",
        );
        let bad = "import {cache, remember} from './shared';
                   export struct Item { x: i32 }
                   const typed: Item[] = cache; remember(Item {x: 1});";
        fixture.write("bad.jx", &format!("{bad} missing();"));
        let mut vm = Vm::default();
        let mut out = Vec::new();
        for _ in 0..2 {
            let err = submit(&mut vm, &fixture, "import {} from './bad';", &mut out).unwrap_err();
            assert_eq!(err.error.message, "unknown function 'missing'");
        }

        fixture.write("bad.jx", bad);
        submit(
            &mut vm,
            &fixture,
            "import {Item} from './bad'; import {cache, escaped} from './shared';",
            &mut out,
        )
        .unwrap();
        let err = submit(&mut vm, &fixture, "cache.push(escaped);", &mut out).unwrap_err();
        assert_eq!(err.error.message, "expected matching struct type");
        submit(
            &mut vm,
            &fixture,
            "print(cache.push(Item {x: 2}));",
            &mut out,
        )
        .unwrap();
        assert_eq!(out, b"1\n");
    }

    #[test]
    fn failed_session_preserves_constraints_on_new_and_existing_typed_globals() {
        for (setup, failing) in [
            ("let cache = [];", "let typed: i32[] = cache; missing();"),
            (
                "let cache = []; let typed: i32[] = [];",
                "typed = cache; missing();",
            ),
        ] {
            let mut vm = Vm::default();
            run(&mut vm, setup).unwrap();
            assert_eq!(
                run(&mut vm, failing).unwrap_err().message,
                "unknown function 'missing'"
            );
            assert!(
                run(&mut vm, "let other: string[] = cache;")
                    .unwrap_err()
                    .message
                    .contains("incompatible array element type")
            );
            assert_eq!(
                run(&mut vm, "print(typed.push(1), cache[0]);").unwrap(),
                "1 1\n"
            );
        }
    }

    #[test]
    fn failed_session_preserves_constraints_required_by_fields_and_array_elements() {
        let mut vm = Vm::default();
        run(
            &mut vm,
            "struct Holder {values: i32[]}
             const holder = Holder {values: []};
             const matrix: [i32[]; 1] = [[]];
             const field = []; const row = []; const new_parent_row = [];
             let saved = 0;
             fn save(rows: i32[][]) { saved = rows; }",
        )
        .unwrap();
        assert_eq!(
            run(
                &mut vm,
                "holder.values = field; matrix[0] = row; save([new_parent_row]); missing();",
            )
            .unwrap_err()
            .message,
            "unknown function 'missing'"
        );
        assert_eq!(
            run(
                &mut vm,
                "field.push(1); row.push(2); new_parent_row.push(3);
                 print(holder.values[0], matrix[0][0], saved[0][0]);",
            )
            .unwrap(),
            "1 2 3\n"
        );
    }

    #[test]
    fn failed_module_preserves_constraints_required_by_surviving_modules() {
        let fixture = Fixture::new();
        fixture.write(
            "shared.jx",
            "export const direct = []; export const row = []; export const nested = [[row]];",
        );
        fixture.write(
            "sink.jx",
            "struct Box {rows: i32[][][]}
             let typed: i32[] = [];
             const state = [[Box {rows: []}]];
             export fn store(a, b) { typed = a; state[0][0].rows = b; }
             export fn show() { print(typed[0], state[0][0].rows[0][0][0]); }",
        );
        fixture.write(
            "bad.jx",
            "import {direct, nested} from './shared'; import {store} from './sink';
             store(direct, nested); missing();",
        );
        let mut vm = Vm::default();
        let mut out = Vec::new();
        let err = submit(&mut vm, &fixture, "import {} from './bad';", &mut out).unwrap_err();
        assert_eq!(err.error.message, "unknown function 'missing'");
        submit(
            &mut vm,
            &fixture,
            "import {direct, row} from './shared'; import {show} from './sink';
             print(direct.push(7), row.push(8)); { show(); }",
            &mut out,
        )
        .unwrap();
        assert_eq!(out, b"1 1\n7 8\n");
    }

    #[test]
    fn failed_import_submission_keeps_only_constraints_required_by_surviving_positions() {
        let fixture = Fixture::new();
        fixture.write("shared.jx", "export const cache = [];");
        let mut vm = Vm::default();
        let mut out = Vec::new();
        run(
            &mut vm,
            "const row = []; const nested = [row];
             const kept = []; const overwritten = []; let keep: i32[] = [];",
        )
        .unwrap();
        let err = submit(
            &mut vm,
            &fixture,
            "import {cache} from './shared';
             const temporary: i32[][] = nested; const imported: i32[] = cache;
             keep = overwritten; keep = kept; missing();",
            &mut out,
        )
        .unwrap_err();
        assert_eq!(err.error.message, "unknown function 'missing'");
        submit(
            &mut vm,
            &fixture,
            "import {cache} from './shared';
             const temporary: bool[][] = nested; const imported: bool[] = cache;
             const reused: bool[] = overwritten;
             print(row.push(true), imported.push(true), reused.push(true), kept.push(9), keep[0]);",
            &mut out,
        )
        .unwrap();
        assert_eq!(out, b"1 1 1 1 9\n");
    }

    #[test]
    fn dynamic_prefix_does_not_skip_typed_arguments_or_omitted_defaults() {
        let mut vm = Vm::default();
        run(
            &mut vm,
            "let shared = []; fn test(a, b: i32[] = a, c: i32 = 1) => b.push(c)",
        )
        .unwrap();
        let err = run(&mut vm, "test(shared, shared, false)").unwrap_err();
        assert_eq!(err.message, "expected an in-range i32 integer");
        run(&mut vm, "const strings: string[] = shared").unwrap();
        assert_eq!(
            run(
                &mut vm,
                "let arr = []; print(test(arr), test(arr, arr, 2), arr)"
            )
            .unwrap(),
            "1 2 [1, 2]\n"
        );
        assert!(run(&mut vm, "test(strings)").is_err());
    }

    #[test]
    fn comparison_branches_preserve_positions_and_do_not_capture_partial_tests() {
        let mut vm = Vm::default();
        let result = run(
            &mut vm,
            "fn test(x,y) => x < y ? 1 : 2\n\
            fn pick(flag,x,y) => (flag ? x : y) ? 7 : 9\n\
            fn count(n) { let i = 0; do { i++ } while (i < n); while i < 4 { i++ } return i; }\n\
            print(test(1.5,2), test(2,1), pick(true, true, 0), pick(false, 0, false), count(2))",
        )
        .unwrap();
        assert_eq!(result, "1 2 7 9 4\n");
        let err = run(&mut vm, "test('s',1)").unwrap_err();
        assert_eq!(
            (err.message.as_str(), err.pos.to_string().as_str()),
            ("expected a number", "1:19")
        );
        assert_eq!(
            run(&mut vm, "pick(false, true, 0)").unwrap_err().message,
            "expected bool"
        );
    }

    #[test]
    fn failed_session_undoes_nested_casts_from_function_arguments() {
        let mut vm = Vm::default();
        run(
            &mut vm,
            "const row = []; const rows = [row]; let assigned: i32[] = [];
             fn fail(p: i32[][]) { missing(); }",
        )
        .unwrap();
        let err = run(&mut vm, "assigned = [1]; fail(rows);").unwrap_err();
        assert_eq!(err.message, "unknown function 'missing'");
        run(&mut vm, "const typed: bool[][] = rows;").unwrap();
        assert_eq!(
            run(&mut vm, "print(row.push(true), assigned.push(2));").unwrap(),
            "1 2\n"
        );
    }

    fn run(vm: &mut Vm, source: &str) -> Result<String> {
        let mut out = Vec::new();
        vm.eval(source, false, &mut out).map_err(|err| err.error)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn struct_construction_evaluates_in_source_order_and_stores_by_slot() {
        let output = run(
            &mut Vm::default(),
            r#"
            let n = 0;
            fn next(): i32 { n += 1; return n; }
            function pass(p: Point): Point { let alias: Point = p; return alias; }
            const p: Point = Point { y: next(), x: next(), };
            struct Point { x: i32, y: i32 }
            struct Empty {}
            const rows: Point[] = [p];
            const fixed: [Point; 2] = [p, pass(rows[0])];
            fixed[1].x += 7;
            print(p, Empty {}, rows[0] == fixed[1], p != Point {x: 9, y: 1});
        "#,
        )
        .unwrap();
        assert_eq!(output, "Point {x: 9, y: 1} Empty {} true true\n");
    }

    #[test]
    fn const_struct_fields_are_mutable_but_bindings_are_not() {
        let mut vm = Vm::default();
        run(&mut vm, "struct P { x: i32 } const p: P = P { x: 1 };").unwrap();
        run(&mut vm, "p.x += 2; { const alias = p; alias.x *= 2; }").unwrap();
        for source in [
            "p = P { x: 0 };",
            "{ const alias = p; alias = P { x: 0 }; }",
        ] {
            assert!(
                run(&mut vm, source)
                    .unwrap_err()
                    .message
                    .contains("cannot assign to const")
            );
        }
        assert_eq!(run(&mut vm, "print(p.x);").unwrap(), "6\n");
    }

    #[test]
    fn compile_time_struct_checks_cover_unexecuted_code_and_forward_types() {
        let mut vm = Vm::default();
        let error = run(&mut vm, "struct P {x: i32} if (false) { P {y: 1}; }").unwrap_err();
        assert!(error.message.contains("unknown field 'y'"));
        // Nothing is committed to the registry after a resolution error.
        run(&mut vm, "struct P {x: i32} struct P2 {x: i32}").unwrap();
        for (source, expected) in [
            ("if (false) { P {}; }", "missing field 'x'"),
            ("fn broken() { Missing {}; }", "unknown struct 'Missing'"),
            (
                "fn broken() { let a: Missing[] = []; }",
                "unknown type 'Missing'",
            ),
            ("struct P {}", "already defined"),
            (
                "struct A {b: [B; 1]} struct B {a: A}",
                "required field cycle",
            ),
            ("let p: P = P2 {x: 1};", "matching struct type"),
            ("let p: [P; 1] = [P2 {x: 1}];", "matching struct type"),
            (
                "let p: P[] = []; p.push(P2 {x: 1});",
                "matching struct type",
            ),
            ("(P {x: 1}).missing;", "property 'missing' not found"),
        ] {
            assert!(
                run(&mut vm, source).unwrap_err().message.contains(expected),
                "{source}"
            );
        }
        let output = run(
            &mut vm,
            r#"
            struct A { b: B }
            struct B { a: A[], empty: [B; 0] }
            const a = A { b: B { a: [], empty: [] } };
            print(a.b.a.length, a.b.empty.length);
        "#,
        )
        .unwrap();
        assert_eq!(output, "0 0\n");
        assert_eq!(
            run(&mut vm, "a.b.a.push(a);").unwrap_err().message,
            "array push would create a cycle"
        );
    }

    #[test]
    fn dynamic_property_update_keeps_target_and_old_value_before_rhs() {
        let mut vm = Vm::default();
        let output = run(
            &mut vm,
            r#"
            const saved = { c: 4 };
            const obj = { fn: [saved], length: 1, };
            let calls = 0;
            function target() { calls += 1; return obj; }
            function index() { calls += 10; return 0; }
            function rhs() {
                saved.c = 50;
                obj.fn[0] = { c: 100 };
                calls += 100;
                return 2;
            }
            target().fn[index()].c += rhs();
            obj.length += 2;
            obj.newKey = saved;
            print(calls, saved.c, obj.fn[0].c, obj.length, obj.missing);
            print(obj, obj.newKey == saved, obj.newKey == { c: 6 });
        "#,
        )
        .unwrap();
        assert_eq!(
            output,
            concat!(
                "111 6 100 3 null\n",
                "{fn: [{c: 100}], length: 3, newKey: {c: 6}} true false\n",
            )
        );
        for source in [
            "obj.fn.length = 0;",
            "obj.fn.length += 1;",
            "'text'.length = 9;",
        ] {
            assert!(
                run(&mut vm, source)
                    .unwrap_err()
                    .message
                    .contains("read-only")
            );
        }
        assert!(
            run(&mut vm, "saved.parent = obj;")
                .unwrap_err()
                .message
                .contains("cycle")
        );
        assert_eq!(
            run(&mut vm, "print(saved.parent, obj.fn.length);").unwrap(),
            "null 1\n"
        );
    }

    #[test]
    fn failed_struct_boundary_leaves_fields_and_shared_array_constraints_unchanged() {
        let mut vm = Vm::default();
        run(
            &mut vm,
            r#"
            struct P { x: i32 }
            struct Record { n: i32, items: [P[]; 2] }
            const p = P { x: 1 };
            const r = Record { n: 2147483647, items: [[], []] };
            const first = [p];
            const rhs = [first, [false]];
            const shared = [];
        "#,
        )
        .unwrap();
        assert!(
            run(&mut vm, "Record { items: [shared, []], n: false };")
                .unwrap_err()
                .message
                .contains("expected an in-range i32")
        );
        assert!(
            run(&mut vm, "r.items = rhs;")
                .unwrap_err()
                .message
                .contains("matching struct type")
        );
        assert!(
            run(&mut vm, "r.n += 1;")
                .unwrap_err()
                .message
                .contains("overflow")
        );
        let output = run(
            &mut vm,
            "let check: bool[] = shared; first[0] = false; print(r, first);",
        )
        .unwrap();
        assert_eq!(output, "Record {n: 2147483647, items: [[], []]} [false]\n");
    }
}

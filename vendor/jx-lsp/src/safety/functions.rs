//! Closed, importable summaries for non-escaping borrow helpers. Only a
//! scalar formula can execute between the reads and a single final store.
//! Thus no callee can observe a delayed write, retain a pointer, or rebind
//! its owner. The ordinary loan pass sees the resulting reads and writes.
pub(crate) mod kernel;
pub(crate) use kernel::Kernel;
mod rewrite;
#[cfg(test)]
mod tests;
use super::loans;
use crate::lexer::{Pos, Result};
use crate::module::Module;
use crate::syntax::{Expr, Expression as E, Param, RecordDecl, Statement as S, Stmt};
use crate::value::{Type, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

// One allocation per declaration. Two aliases of a struct share this token;
// equal field lists from different modules do not imply nominal equality.
pub(super) type Layout = Rc<HashSet<String>>;
pub(super) type Structs = HashMap<String, Layout>;

#[derive(Default, Clone)]
pub(crate) struct Scope {
    pub(crate) results: crate::recover::Bindings,
    pub(crate) nullable: crate::syntax::nullable::Bindings,
    helpers: HashMap<String, Rc<Helper>>,
    structs: Structs,
    kernels: HashMap<String, Kernel>,
    maps: HashMap<String, crate::stdlib::Builtin>,
    // Projections have no runtime symbol, and formulas use a hidden one.
    // Keep their source bindings reserved across successful REPL submissions.
    pub(crate) aliases: HashMap<String, Pos>,
}

impl Scope {
    pub(crate) fn extend(&mut self, other: Scope) {
        self.results.extend(other.results);
        self.nullable.extend(other.nullable);
        self.helpers.extend(other.helpers);
        self.structs.extend(other.structs);
        self.kernels.extend(other.kernels);
        self.maps.extend(other.maps);
        self.aliases.extend(other.aliases);
    }

    fn imports<'a>(module: &mut Module, dependency: impl Fn(&Path) -> &'a Scope) -> Self {
        let mut scope = Self::default();
        for import in &mut module.imports {
            let source = dependency(&import.target);
            import.names.retain_mut(|item| {
                scope.nullable.import(&source.nullable, item);
                if let Some(&builtin) = source.maps.get(&item.exported) {
                    scope.maps.insert(item.name.clone(), builtin);
                }
                if let Some(kernel) = source.kernels.get(&item.exported) {
                    scope.kernels.insert(item.name.clone(), kernel.clone());
                }
                if let Some(layout) = source.structs.get(&item.exported) {
                    scope.structs.insert(item.name.clone(), Rc::clone(layout));
                }
                let Some(helper) = source.helpers.get(&item.exported) else {
                    return true;
                };
                scope.helpers.insert(item.name.clone(), Rc::clone(helper));
                scope.aliases.insert(item.name.clone(), item.pos);
                if matches!(helper.effect, Effect::Project { .. }) {
                    // Keep the dependency itself, including initialization.
                    return false;
                }
                item.name.push_str("#borrow");
                item.exported.push_str("#borrow");
                true
            });
        }
        scope
    }
}

struct Helper {
    params: Vec<String>,
    effect: Effect,
}
enum Effect {
    // A value-only callee can read several loans and commit at most one write.
    Formula {
        borrowed: Vec<bool>,
        write: Option<usize>,
    },
    // Return the caller's place, never the address of the parameter slot.
    Project {
        ty: Type,
        part: Part,
    },
}
enum Bound {
    Constant(i32),
    Argument { slot: usize, cast: bool },
}
enum Part {
    Index(Bound),
    Range(Bound, Bound),
    Field(String, Option<Layout>),
}

pub(crate) fn prepare<'a>(
    program: &mut Module,
    nullable_syntax: bool,
    mut module: bool,
    mut marked: HashSet<Pos>,
    session: Option<&Scope>,
    dependency: impl Fn(&Path) -> &'a Scope,
) -> Result<()> {
    // Before nullable rewrites and borrow lowering change the source shape.
    program.trust = super::trust::collect(program);
    let imports = Scope::imports(program, dependency);
    if program.path.is_none() {
        program.loans = imports.clone();
    }
    for &builtin in program.builtins {
        if matches!(
            builtin,
            crate::stdlib::Builtin::StartMap
                | crate::stdlib::Builtin::PlanMap
                | crate::stdlib::Builtin::PlanWriteMap
        ) {
            program.loans.maps.insert(builtin.name().into(), builtin);
        }
    }
    let mut visible = session.cloned().unwrap_or_default();
    visible.extend(imports);
    visible.nullable.check(
        &mut program.body,
        nullable_syntax,
        &program.interfaces,
        program.path.as_ref().map(|_| &program.exports),
        &mut program.loans.nullable,
    )?;
    let Scope {
        mut helpers,
        mut structs,
        mut kernels,
        maps,
        ..
    } = visible;
    // Register layouts before validating even unused or forward projections.
    for stmt in &program.body {
        // Check before a new projection declaration could disappear.
        if let Some(previous) = session
            && let Some(name) = stmt
                .kind
                .declared_names()
                .find(|n| previous.aliases.contains_key(*n))
        {
            return Err(stmt.kind.duplicate_name(name, stmt.pos));
        }
        if let S::StructDecl(n, fields, RecordDecl::Struct) = &stmt.kind {
            let layout = Rc::new(
                fields
                    .iter()
                    .filter(|f| f.ty == Type::I32)
                    .map(|f| f.name.clone())
                    .collect(),
            );
            if program.exports.contains(n) {
                program.loans.structs.insert(n.clone(), Rc::clone(&layout));
            }
            structs.insert(n.clone(), layout);
        }
    }
    Kernel::collect(program, &mut kernels);
    if !module && marked.is_empty() && helpers.is_empty() && maps.is_empty() {
        return Ok(());
    }
    let mut projections = HashSet::new();
    for stmt in &mut program.body {
        let S::Function(n, params, result, body) = &mut stmt.kind else {
            continue;
        };
        if !marked.contains(&stmt.pos) {
            continue;
        }
        let Some(mut helper) = summarize(params, result, body)? else {
            continue;
        };
        if let Effect::Project { ty, part } = &mut helper.effect {
            match (ty, part) {
                (Type::Dynamic, _) => (),
                (Type::Array(t, _) | Type::DynArray(t), Part::Index(_) | Part::Range(..))
                    if **t == Type::I32 => {}
                (Type::Named(record), Part::Field(field, layout))
                    if structs
                        .get(record)
                        .is_some_and(|fields| fields.contains(field)) =>
                {
                    *layout = Some(Rc::clone(&structs[record]));
                }
                _ => {
                    return Err(stmt
                        .pos
                        .error("returned borrow requires an i32 element or a named i32 field"));
                }
            }
            projections.insert(stmt.pos);
        }
        let helper = Rc::new(helper);
        if program.exports.remove(n) {
            if program.path.is_none() {
                program.loans.aliases.insert(n.clone(), stmt.pos);
            }
            program.loans.helpers.insert(n.clone(), Rc::clone(&helper));
            if matches!(helper.effect, Effect::Formula { .. }) {
                program.exports.insert(format!("{n}#borrow"));
            }
        }
        helpers.insert(n.clone(), helper);
        marked.remove(&stmt.pos);
        // No unchecked source call can enter a lowered formula directly.
        n.push_str("#borrow");
    }
    program.body.retain(|s| !projections.contains(&s.pos));
    if !helpers.is_empty() || !maps.is_empty() {
        rewrite::calls(
            &helpers,
            &structs,
            &maps,
            &kernels,
            program,
            &mut marked,
            &mut module,
        )?;
    }
    for stmt in &mut program.body {
        if let S::Function(_, params, _, body) = &mut stmt.kind
            && marked.contains(&stmt.pos)
        {
            loans::lower(params, body, false, &structs)?;
        }
    }
    if module {
        loans::lower(&[], &mut program.body, true, &structs)?;
    }
    Ok(())
}

fn projection(params: &[Param], result: &Type, place: &Expr) -> Result<Effect> {
    let bad = || {
        place.pos.error("an address cannot escape; only a field or element of a caller parameter may be returned")
    };
    let Some(owner) = params.first() else {
        return Err(bad());
    };
    let (base, part) = match &place.kind {
        E::Index(a, i) => {
            // Consume every additional argument exactly once in source
            // order. Never duplicate, drop, or permute a caller's effects.
            let mut next = 1;
            let mut bound = |e: &Expr| match &e.kind {
                E::Literal(Value::Int(n)) => Ok(Bound::Constant(*n)),
                E::Name(n)
                    if params.get(next).is_some_and(|p| {
                        p.name == *n && matches!(p.ty, Type::Dynamic | Type::I32)
                    }) =>
                {
                    let slot = next;
                    next += 1;
                    Ok(Bound::Argument {
                        slot,
                        cast: params[slot].ty == Type::I32,
                    })
                }
                _ => Err(bad()),
            };
            let part = match &i.kind {
                E::Binary("#range", lo, hi) => Part::Range(bound(lo)?, bound(hi)?),
                _ => Part::Index(bound(i)?),
            };
            if next != params.len() {
                return Err(bad());
            }
            (a, part)
        }
        E::Property(s, n) if params.len() == 1 => (s, Part::Field(n.clone(), None)),
        _ => return Err(bad()),
    };
    if *result != Type::Dynamic || !matches!(&base.kind,E::Name(n) if *n==owner.name) {
        return Err(bad());
    }
    Ok(Effect::Project {
        ty: owner.ty.clone(),
        part,
    })
}

fn raw_param(params: &[Param], base: &Expr, index: &Expr) -> Option<usize> {
    if let E::Unary("#raw", p) = &base.kind
        && let E::Name(name) = &p.kind
        && matches!(index.kind, E::Literal(Value::Int(0)))
    {
        params
            .iter()
            .position(|p| p.name == *name && p.ty == Type::Dynamic)
    } else {
        None
    }
}
fn formula(
    e: &mut Expr,
    params: &[Param],
    borrowed: &mut [bool],
    plain: &mut [bool],
) -> Option<()> {
    match &mut e.kind {
        E::Literal(_) => (),
        E::Name(n) => plain[params.iter().position(|p| p.name == *n)?] = true,
        E::Index(base, i) => {
            let slot = raw_param(params, base, i)?;
            borrowed[slot] = true;
            e.kind = E::Name(params[slot].name.clone());
        }
        E::Unary("-" | "!" | "~", arg) => formula(arg, params, borrowed, plain)?,
        E::Arithmetic(_, args) => {
            for arg in &mut args.values {
                formula(arg, params, borrowed, plain)?;
            }
            // A closed borrow formula cannot perform an implicit method call.
            e.kind.restrict_arithmetic();
        }
        E::ShortCircuit(_, a, b) | E::Binary(_, a, b) => {
            formula(a, params, borrowed, plain)?;
            formula(b, params, borrowed, plain)?;
        }
        E::Choose(t, a, b) => {
            for v in [t, a, b] {
                formula(v, params, borrowed, plain)?;
            }
        }
        // Includes global names, other calls, container construction and
        // storing a reference. Leave these for mandatory rejection.
        _ => return None,
    }
    Some(())
}
fn summarize(params: &[Param], result: &Type, body: &mut [Stmt]) -> Result<Option<Helper>> {
    let [stmt] = body else { return Ok(None) };
    if params.len() > 64
        || params
            .iter()
            .any(|p| p.pattern.is_some() || p.default.is_some())
    {
        return Ok(None);
    }
    let names = || params.iter().map(|p| p.name.clone()).collect();
    if let S::Return(Expr {
        kind: E::Unary("&", target),
        ..
    }) = &stmt.kind
    {
        return Ok(Some(Helper {
            params: names(),
            effect: projection(params, result, target)?,
        }));
    }
    let (mut value, write, op) = match &stmt.kind {
        S::Return(e) => (e.clone(), None, None),
        S::AssignIndex {
            target,
            index,
            rhs,
            update,
        } if *result == Type::Dynamic => {
            let Some(slot) = raw_param(params, target, index) else {
                return Ok(None);
            };
            (rhs.clone(), Some(slot), update.as_ref())
        }
        _ => return Ok(None),
    };
    let mut borrowed = vec![false; params.len()];
    let mut plain = borrowed.clone();
    if let Some(slot) = write {
        borrowed[slot] = true;
    }
    if formula(&mut value, params, &mut borrowed, &mut plain).is_none() || !borrowed.contains(&true)
    {
        return Ok(None);
    }
    if !matches!(
        result,
        Type::Dynamic
            | Type::I32
            | Type::I64
            | Type::U64
            | Type::Bool
            | Type::Number
            | Type::String
    ) {
        return Err(stmt.pos.error("borrow formulas require a scalar result"));
    }
    for (i, p) in params.iter().enumerate() {
        if borrowed[i] && plain[i] {
            return Err(p
                .pos
                .error("a borrow parameter cannot be copied or retained; read it with raw p[0]"));
        }
        if !matches!(
            p.ty,
            Type::Dynamic
                | Type::I32
                | Type::I64
                | Type::U64
                | Type::Bool
                | Type::String
                | Type::Number
        ) {
            return Err(p.pos.error("borrow formulas require scalar arguments"));
        }
    }
    if let (Some(slot), Some(op)) = (write, op) {
        let old = Expr {
            kind: E::Name(params[slot].name.clone()),
            pos: stmt.pos,
        };
        value = Expr {
            pos: op.op_pos,
            kind: E::update_value(op.op, old, value),
        };
    }
    stmt.kind = S::Return(value);
    Ok(Some(Helper {
        params: names(),
        effect: Effect::Formula { borrowed, write },
    }))
}

//! Make the helper's accesses explicit at the call site before building the
//! lexical CFG. Source-order arguments stay in the original CallArgs.
use super::*;
use crate::syntax::{CallArgs, bind_named};

type Bindings = HashMap<String, Type>;
fn bind(s: &Stmt, scope: &mut Bindings) {
    match &s.kind {
        S::Define(p, mutable, e) => {
            let ty = match &e.kind {
                E::Record(crate::syntax::RecordKind::Named(n), _)
                    if !mutable && p.ty == Type::Dynamic =>
                {
                    Type::Named(n.clone())
                }
                _ => p.ty.clone(),
            };
            scope.insert(p.name.clone(), ty);
        }
        S::DefinePattern(pattern, ..) => {
            for b in &pattern.bindings {
                scope.insert(b.name.clone(), Type::Dynamic);
            }
        }
        _ => {}
    }
}
struct Pass<'a> {
    helpers: &'a HashMap<String, Rc<Helper>>,
    structs: &'a Structs,
    maps: &'a HashMap<String, crate::stdlib::Builtin>,
    kernels: &'a HashMap<String, Kernel>,
    scopes: Vec<Bindings>,
    changed: bool,
    restricted: bool,
    used: HashSet<String>,
}
pub(super) fn calls(
    helpers: &HashMap<String, Rc<Helper>>,
    structs: &Structs,
    maps: &HashMap<String, crate::stdlib::Builtin>,
    kernels: &HashMap<String, Kernel>,
    program: &mut Module,
    marked: &mut HashSet<Pos>,
    module: &mut bool,
) -> Result<()> {
    let body = &mut program.body;
    let mut pass = Pass {
        helpers,
        structs,
        maps,
        kernels,
        scopes: vec![],
        changed: false,
        restricted: false,
        used: HashSet::new(),
    };
    for stmt in &mut *body {
        if let S::Function(n, params, _, code) = &mut stmt.kind
            && !n.ends_with("#borrow")
        {
            let mut scope = Bindings::new();
            for p in &*params {
                for (n, _) in p.bound_names() {
                    scope.insert(
                        n.into(),
                        if p.pattern.is_none() {
                            p.ty.clone()
                        } else {
                            Type::Dynamic
                        },
                    );
                }
            }
            pass.scopes.push(scope);
            // These contexts never enter the loan CFG. Don't let calls in
            // them fall through to a late lookup of the original name.
            pass.restricted = true;
            for p in params {
                if let Some(pattern) = &mut p.pattern {
                    for default in pattern.defaults_mut() {
                        pass.expr(default)?;
                    }
                }
                if let Some(default) = &mut p.default {
                    pass.expr(default)?;
                }
            }
            if let Some(args) = program.parents.get_mut(n).and_then(|p| p.args.as_mut()) {
                for e in &mut args.values {
                    pass.expr(e)?;
                }
            }
            if let Some(components) = program.components.get_mut(n) {
                for component in &mut components.items {
                    for e in &mut component.args.values {
                        pass.expr(e)?;
                    }
                }
            }
            pass.restricted = n.starts_with('#');
            pass.list(code)?;
            pass.restricted = false;
            pass.scopes.pop();
            if std::mem::take(&mut pass.changed) {
                marked.insert(stmt.pos);
            }
        }
    }
    pass.list(body)?;
    *module |= pass.changed;
    // Private formulas have no entry point except rewritten calls. Do not
    // require a phantom AOT specialization for an unused generic helper.
    body.retain(|s| !matches!(&s.kind,S::Function(n,..) if n.ends_with("#borrow") && !program.exports.contains(n) && !pass.used.contains(n)));
    Ok(())
}
fn zero(pos: Pos) -> Expr {
    Expr {
        pos,
        kind: E::Literal(Value::Int(0)),
    }
}
fn access(arg: &Expr) -> Expr {
    let pos = arg.pos;
    let base = Expr {
        pos,
        kind: E::Unary("#raw", Box::new(arg.clone())),
    };
    Expr {
        pos,
        kind: E::Index(Box::new(base), Box::new(zero(pos))),
    }
}
impl<'a> Pass<'a> {
    fn lookup(&self, name: &str) -> Option<&Type> {
        self.scopes.iter().rev().find_map(|scope| scope.get(name))
    }
    fn helper(&self, n: &str, pos: Pos) -> Result<Option<&'a Helper>> {
        let helper = self.helpers.get(n).filter(|_| self.lookup(n).is_none());
        if self.restricted && helper.is_some() {
            return Err(pos.error("borrow helpers are not supported in defaults or classes"));
        }
        Ok(helper.map(Rc::as_ref))
    }
    fn list(&mut self, body: &mut [Stmt]) -> Result<()> {
        let mut scope = Bindings::new();
        for s in &*body {
            bind(s, &mut scope);
        }
        self.scopes.push(scope);
        for s in body {
            self.stmt(s)?;
        }
        self.scopes.pop();
        Ok(())
    }
    fn project(
        &self,
        args: &CallArgs,
        count: usize,
        ty: &Type,
        part: &Part,
        pos: Pos,
    ) -> Result<Expr> {
        if !args.named.is_empty() || args.values.len() != count {
            return Err(pos.error(format!(
                "returning this borrow requires {count} positional arguments"
            )));
        }
        let owner = &args.values[0];
        let E::Name(n) = &owner.kind else {
            return Err(owner
                .pos
                .error("returned borrow requires a stable caller binding"));
        };
        let matches_owner = match part {
            Part::Field(_, Some(required)) => matches!(self.lookup(n), Some(Type::Named(name))
                if self.structs.get(name).is_some_and(|actual| Rc::ptr_eq(actual, required))),
            _ => *ty == Type::Dynamic || self.lookup(n) == Some(ty),
        };
        if !matches_owner {
            return Err(owner
                .pos
                .error("returned borrow needs the same known owner type as its parameter"));
        }
        let base = Box::new(owner.clone());
        let bound = |b: &Bound| match *b {
            Bound::Constant(n) => Expr {
                pos: owner.pos,
                kind: E::Literal(Value::Int(n)),
            },
            Bound::Argument { slot, cast } => {
                let value = args.values[slot].clone();
                if cast && !matches!(value.kind, E::Literal(Value::Int(_))) {
                    Expr {
                        pos: owner.pos,
                        kind: E::Unary("#loan_i32", Box::new(value)),
                    }
                } else {
                    value
                }
            }
        };
        let place = match part {
            Part::Index(i) => E::Index(base, Box::new(bound(i))),
            Part::Range(lo, hi) => E::Index(
                base,
                Box::new(Expr {
                    pos: owner.pos,
                    kind: E::Binary("#range", Box::new(bound(lo)), Box::new(bound(hi))),
                }),
            ),
            Part::Field(n, _) => E::Property(base, n.clone()),
        };
        Ok(Expr {
            pos,
            kind: E::Unary("&", Box::new(Expr { pos, kind: place })),
        })
    }
    fn invoke(&mut self, e: &mut Expr, statement: bool) -> Result<Option<Expr>> {
        let E::Call(n, args) = &mut e.kind else {
            return Ok(None);
        };
        let Some(helper) = self.helper(n, e.pos)? else {
            return Ok(None);
        };
        let Effect::Formula { borrowed, write } = &helper.effect else {
            return Err(e
                .pos
                .error("returned borrow must initialize a local binding; it cannot escape"));
        };
        if write.is_some() && !statement {
            return Err(e
                .pos
                .error("a writing borrow helper must be a standalone statement"));
        }
        let slots = bind_named(
            n,
            &helper.params,
            helper.params.len(),
            args.values.len(),
            &args.named,
            e.pos,
        )?;
        let mut target = None;
        let mut reads = HashSet::new();
        for (arg, slot) in args.values.iter_mut().zip(slots) {
            if !borrowed[slot] {
                continue;
            }
            let E::Name(binding) = &arg.kind else {
                return Err(arg
                    .pos
                    .error("pass a named scoped borrow to this parameter"));
            };
            if Some(slot) == *write {
                target = Some(arg.clone());
            } else {
                reads.insert(binding.clone());
            }
            *arg = access(arg);
        }
        if let Some(Expr {
            kind: E::Name(name),
            pos,
        }) = &target
            && reads.contains(name)
        {
            return Err(pos.error(
                "borrow conflict: the same loan cannot be both reader and writer arguments",
            ));
        }
        n.push_str("#borrow");
        self.used.insert(n.clone());
        self.changed = true;
        Ok(target)
    }
    fn stmt(&mut self, s: &mut Stmt) -> Result<()> {
        match &mut s.kind {
            S::Define(_, _, e) => {
                if let E::Call(n, args) = &e.kind
                    && let Some(Helper {
                        effect: Effect::Project { ty, part },
                        params,
                    }) = self.helper(n, e.pos)?
                {
                    *e = self.project(args, params.len(), ty, part, e.pos)?;
                    self.changed = true;
                }
                self.expr(e)?;
            }
            S::Evaluate(e) => {
                // A leading positional & argument can be scoped to the
                // statement. Never hoist across an argument or a lazy test.
                if let E::Call(n, args) = &mut e.kind
                    && let Some(Helper {
                        effect: Effect::Formula { borrowed, .. },
                        ..
                    }) = self.helper(n, e.pos)?
                    && borrowed.first() == Some(&true)
                    && args.values.len() > args.named.len()
                    && matches!(args.values[0].kind, E::Unary("&", _))
                {
                    let pos = e.pos;
                    let name = "#temporary".to_string();
                    let arg = &mut args.values[0];
                    let use_at = arg.pos;
                    let mut init = std::mem::replace(
                        arg,
                        Expr {
                            pos: use_at,
                            kind: E::Name(name.clone()),
                        },
                    );
                    init.pos = pos;
                    let param = Param {
                        rest: false,
                        name,
                        ty: Type::Dynamic,
                        pos,
                        default: None,
                        default_source: None,
                        pattern: None,
                    };
                    let call = std::mem::replace(
                        s,
                        Stmt {
                            pos,
                            kind: S::Break,
                        },
                    );
                    let mut block = vec![
                        Stmt {
                            pos,
                            kind: S::Define(param, false, init),
                        },
                        call,
                    ];
                    self.list(&mut block)?;
                    s.kind = S::Block(block);
                    return Ok(());
                }
                if let Some(target) = self.invoke(e, true)? {
                    self.expr(e)?;
                    let pos = target.pos;
                    let base = Expr {
                        pos,
                        kind: E::Unary("#raw", Box::new(target)),
                    };
                    let rhs = std::mem::replace(e, zero(pos));
                    s.kind = S::AssignIndex {
                        target: Box::new(base),
                        index: Box::new(zero(pos)),
                        rhs,
                        update: None,
                    };
                } else {
                    self.expr(e)?;
                }
            }
            S::Assign(n, _) if self.helper(n, s.pos)?.is_some() => {
                return Err(s.pos.error(format!("cannot assign to borrow helper '{n}'")));
            }
            S::DefinePattern(pattern, _, v) => {
                self.expr(v)?;
                for default in pattern.defaults_mut() {
                    self.expr(default)?;
                }
            }
            S::Assign(_, v) | S::Return(v) | S::Throw(v) => self.expr(v)?,
            S::AssignIndex {
                target, index, rhs, ..
            } => {
                self.expr(target)?;
                self.expr(index)?;
                self.expr(rhs)?;
            }
            S::AssignProperty { target, rhs, .. } => {
                self.expr(target)?;
                self.expr(rhs)?;
            }
            S::Defer { call, .. } => {
                if let E::Call(n, _) = &call.kind
                    && self.helper(n, call.pos)?.is_some()
                {
                    return Err(call.pos.error("cannot defer a borrow helper"));
                }
                self.expr(call)?;
            }
            S::Print(args) => {
                for e in args {
                    self.expr(e)?;
                }
            }
            S::Try(a, b) => {
                self.list(a)?;
                self.list(b)?;
            }
            S::If(t, a, b) => {
                self.expr(t)?;
                self.list(a)?;
                self.list(b)?;
            }
            S::Block(body) => self.list(body)?,
            S::While(t, b) | S::DoWhile(t, b) => {
                self.expr(t)?;
                self.list(b)?;
            }
            S::Switch(v, arms) => {
                self.expr(v)?;
                for a in arms {
                    if let Some(t) = &mut a.test {
                        self.expr(t)?;
                    }
                    self.list(&mut a.body)?;
                }
            }
            S::For {
                init,
                test,
                step,
                body,
            } => {
                let mut scope = Bindings::new();
                if let Some(s) = init.as_ref() {
                    bind(s, &mut scope);
                }
                self.scopes.push(scope);
                if let Some(s) = init {
                    self.stmt(s)?;
                }
                self.expr(test)?;
                if let Some(s) = step {
                    self.stmt(s)?;
                }
                self.list(body)?;
                self.scopes.pop();
            }
            S::ForIn {
                source, end, body, ..
            } => {
                self.expr(source)?;
                if let Some(e) = end {
                    self.expr(e)?;
                }
                self.list(body)?;
            }
            S::Function(..) | S::StructDecl(..) | S::Break | S::Continue => (),
        }
        Ok(())
    }
    fn expr(&mut self, e: &mut Expr) -> Result<()> {
        self.invoke(e, false)?;
        // Only a resolved builtin gets this special argument. A shadowed
        // parameter, local or loop binding never names a global transform.
        if let E::Call(n, args) = &mut e.kind
            && let Some(&builtin) = self.maps.get(n)
            && self.lookup(n).is_none()
        {
            builtin.check(args.values.len(), !args.named.is_empty(), e.pos)?;
            let arg = args.values.last_mut().unwrap();
            let kernel = match &arg.kind {
                E::Name(name) if self.lookup(name).is_none() => self.kernels.get(name),
                _ => None,
            }.ok_or_else(|| arg.pos.error(format!("{} requires a named, closed fn(i32): i32 with scalar constants, branches and closed calls only (at most 64 nodes and 8 call levels)", builtin.name())))?;
            arg.kind = E::Literal(Value::Kernel(kernel.clone()));
        }
        match &mut e.kind {
            E::Name(n) if self.helper(n, e.pos)?.is_some() => {
                return Err(e.pos.error(format!("borrow helper '{n}' must be called")));
            }
            E::Name(_) | E::Literal(_) => (),
            E::Unary(_, v) | E::Property(v, _) => self.expr(v)?,
            E::ShortCircuit(_, a, b) | E::Binary(_, a, b) | E::Index(a, b) => {
                self.expr(a)?;
                self.expr(b)?;
            }
            E::Choose(t, a, b) => {
                self.expr(t)?;
                self.expr(a)?;
                self.expr(b)?;
            }
            E::Call(_, args) | E::MethodCall { args, .. } | E::Arithmetic(_, args) => {
                for a in &mut args.values {
                    self.expr(a)?;
                }
            }
            E::Template(args) | E::Spread(_, args) | E::Array(args) => {
                for a in args {
                    self.expr(a)?;
                }
            }
            E::Record(_, fields) => {
                for f in fields {
                    self.expr(&mut f.value)?;
                }
            }
        }
        Ok(())
    }
}

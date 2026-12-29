//! Resolve by declaration, never by spelling alone. The first walk rewrites
//! closure bodies and records which enclosing bindings escape. Only then can
//! earlier reads and writes in the owner be redirected to the same cells.
use super::*;
use std::mem;

#[derive(Clone)]
struct Binding {
    pos: Pos,
    ty: Type,
    callback: bool,
    storage: Storage,
}

#[derive(Clone, Copy, PartialEq)]
enum Storage {
    Constant,
    Local,
    Parameter,
    Pattern,
    Global,
}

impl Binding {
    fn slot(&self, name: &str) -> String {
        if self.storage == Storage::Parameter {
            format!("#slot@{}", self.pos)
        } else {
            name.into()
        }
    }

    fn cell(&self) -> String {
        format!("Cell@{}", self.pos)
    }

    fn field(&self) -> String {
        format!("#capture@{}", self.pos)
    }
}

struct Environment {
    boundary: usize,
    seen: HashSet<Pos>,
    fields: Vec<Param>,
    arguments: Vec<Expr>,
}

pub(super) struct Pass<'a> {
    sites: &'a mut HashMap<String, Literal>,
    interfaces: &'a HashMap<String, Vec<InterfaceMethod>>,
    parents: &'a mut HashMap<String, Parent>,
    functions: HashMap<String, (Vec<Type>, Type)>,
    scopes: Vec<HashMap<String, Binding>>,
    environments: Vec<Environment>,
    lambda_results: HashMap<String, Type>,
    cells: HashSet<Pos>,
    generated: Vec<Stmt>,
    rewriting: bool,
}

impl<'a> Pass<'a> {
    pub(super) fn new(
        sites: &'a mut HashMap<String, Literal>,
        interfaces: &'a HashMap<String, Vec<InterfaceMethod>>,
        parents: &'a mut HashMap<String, Parent>,
    ) -> Self {
        Self {
            sites,
            interfaces,
            parents,
            functions: HashMap::new(),
            scopes: vec![],
            environments: vec![],
            lambda_results: HashMap::new(),
            cells: HashSet::new(),
            generated: vec![],
            rewriting: false,
        }
    }

    // A single return after straight-line statements is enough to know
    // that the result can be called. It does not constrain its static type.
    fn returned_lambda(&self, body: &[Stmt]) -> Option<Type> {
        let (stmt, prefix) = body.split_last()?;
        let Statement::Return(result) = &stmt.kind else {
            return None;
        };
        let mut value = result;
        for prior in prefix.iter().rev() {
            match &prior.kind {
                Statement::Define(p, false, rhs) if matches!(&value.kind, Expression::Name(n) if n == &p.name) =>
                {
                    value = rhs;
                }
                Statement::Define(..) | Statement::Assign(..) => {}
                _ => return None,
            }
        }
        if let Expression::Call(site, _) = &value.kind
            && self.sites.get(site).is_some_and(|l| l.interface.is_empty())
        {
            return Some(Type::Named(site.clone()));
        }
        None
    }

    pub(super) fn convert(&mut self, body: &mut Vec<Stmt>) -> Result<()> {
        for (name, literal) in self.sites.iter() {
            if literal.interface.is_empty()
                && let Some(result) = self.returned_lambda(&literal.body)
            {
                self.lambda_results.insert(name.clone(), result);
            }
        }
        for s in body.iter() {
            if let Statement::Function(name, params, result, body) = &s.kind {
                let mut result = result.clone();
                if result == Type::Dynamic
                    && let Some(ty) = self.returned_lambda(body)
                {
                    result = ty;
                }
                self.functions.insert(
                    name.clone(),
                    (params.iter().map(|p| p.ty.clone()).collect(), result),
                );
            }
        }
        self.block(body)?;
        if !self.cells.is_empty() {
            self.rewriting = true;
            self.block(body)?;
        }
        body.append(&mut self.generated);
        Ok(())
    }

    fn lookup(&self, name: &str) -> Option<(usize, &Binding)> {
        self.scopes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, s)| Some((i, s.get(name)?)))
    }

    fn callable(&self, ty: &Type) -> bool {
        matches!(ty, Type::Named(name) if crate::value::closure_interface(name).is_some()
            || self.interfaces.get(name).is_some_and(|s| callback(s).is_some()))
    }

    fn enter(&mut self, body: &[Stmt]) {
        let mut scope: HashMap<String, Binding> = HashMap::new();
        for s in body {
            match &s.kind {
                Statement::Define(p, mutable, rhs) => {
                    // Knowing a call target does not constrain a dynamic let.
                    let mut ty = p.ty.clone();
                    if !self.rewriting
                        && ty == Type::Dynamic
                        && let Expression::Name(name) = &rhs.kind
                        && let Some(source) = scope
                            .get(name)
                            .or_else(|| self.lookup(name).map(|(_, b)| b))
                        && source.callback
                    {
                        ty = source.ty.clone();
                    }
                    if !self.rewriting
                        && ty == Type::Dynamic
                        && let Expression::Call(name, _) = &rhs.kind
                    {
                        if let Some(l) = self.sites.get(name) {
                            ty = Type::Named(if l.interface.is_empty() {
                                name.clone()
                            } else {
                                l.interface.clone()
                            });
                        } else if let Some(binding) = scope
                            .get(name)
                            .or_else(|| self.lookup(name).map(|(_, b)| b))
                        {
                            if let Type::Named(site) = &binding.ty
                                && let Some(result) = self.lambda_results.get(site)
                            {
                                ty = result.clone();
                            }
                        } else if let Some((_, result)) = self.functions.get(name)
                            && self.callable(result)
                        {
                            ty = result.clone();
                        }
                    }
                    let storage = if self.scopes.is_empty() {
                        Storage::Global
                    } else if *mutable {
                        Storage::Local
                    } else {
                        Storage::Constant
                    };
                    scope.insert(
                        p.name.clone(),
                        Binding {
                            pos: p.pos,
                            callback: self.callable(&ty),
                            ty: if *mutable { p.ty.clone() } else { ty },
                            storage,
                        },
                    );
                }
                Statement::DefinePattern(p, ..) => {
                    for b in &p.bindings {
                        let storage = if self.scopes.is_empty() {
                            Storage::Global
                        } else {
                            Storage::Pattern
                        };
                        scope.insert(
                            b.name.clone(),
                            Binding {
                                pos: b.name_pos,
                                ty: Type::Dynamic,
                                callback: false,
                                storage,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        self.scopes.push(scope);
    }

    fn function(&mut self, params: &[Param], body: &mut Vec<Stmt>) -> Result<()> {
        let mut scope = HashMap::new();
        for p in params {
            for (name, pos) in p.bound_names() {
                let storage = if p.pattern.is_some() {
                    Storage::Pattern
                } else {
                    Storage::Parameter
                };
                scope.insert(
                    name.into(),
                    Binding {
                        pos,
                        ty: p.ty.clone(),
                        callback: self.callable(&p.ty),
                        storage,
                    },
                );
            }
        }
        self.scopes.push(scope);
        self.block(body)?;
        let scope = self.scopes.pop().unwrap();
        if self.rewriting {
            let mut prefix = vec![];
            for p in params {
                if self.cells.contains(&p.pos) {
                    let b = &scope[&p.name];
                    prefix.push(Stmt {
                        pos: p.pos,
                        kind: Statement::Define(
                            param(b.slot(&p.name), Type::Named(b.cell()), p.pos),
                            false,
                            cell_init(b, variable(&p.name, p.pos)),
                        ),
                    });
                }
            }
            body.splice(..0, prefix);
        }
        Ok(())
    }

    fn block(&mut self, body: &mut [Stmt]) -> Result<()> {
        self.enter(body);
        for stmt in body {
            self.statement(stmt)?;
        }
        self.scopes.pop();
        Ok(())
    }

    // Return the replacement read. Assignments use the same place, preserving
    // the original RHS (including the read-before-write of compound updates).
    fn access(&mut self, name: &str, pos: Pos, write: bool) -> Result<Option<Expr>> {
        let Some((level, b)) = self.lookup(name) else {
            return Ok(None);
        };
        if b.storage == Storage::Global {
            return Ok(None);
        }
        let cell = if !self.rewriting
            && let Some(env) = self.environments.last()
        {
            if level >= env.boundary {
                return Ok(None);
            }
            if b.storage == Storage::Pattern {
                return Err(pos.error("destructured bindings cannot be captured"));
            }
            let b = b.clone();
            let constant = b.storage == Storage::Constant;
            if constant && write {
                return Err(pos.error(format!("cannot assign to const '{name}'")));
            }
            let field = b.field();
            // Thread the original cell through each intervening closure,
            // even when only the innermost body reads the binding.
            let mut source = variable(&b.slot(name), pos);
            for env in &mut self.environments {
                if level < env.boundary {
                    if env.seen.insert(b.pos) {
                        let ty = if constant {
                            b.ty.clone()
                        } else {
                            Type::Named(b.cell())
                        };
                        env.fields.push(param(field.clone(), ty, b.pos));
                        env.arguments.push(source);
                    }
                    source = property(variable("#this", pos), field.clone());
                }
            }
            if constant {
                return Ok(Some(source));
            }
            if self.cells.insert(b.pos) {
                let value = FieldDecl {
                    name: "#value".into(),
                    ty: b.ty.clone(),
                    pos: b.pos,
                };
                self.generated.push(Stmt {
                    pos: b.pos,
                    kind: Statement::StructDecl(b.cell(), vec![value], RecordDecl::Struct),
                });
            }
            source
        } else if self.rewriting && self.cells.contains(&b.pos) {
            variable(&b.slot(name), pos)
        } else {
            return Ok(None);
        };
        Ok(Some(property(cell, "#value".into())))
    }

    fn literal(&mut self, class: &str, args: &mut CallArgs, mut literal: Literal) -> Result<()> {
        let pos = literal.pos;
        let sig = self
            .interfaces
            .get(&literal.interface)
            .and_then(|s| callback(s));
        if !literal.interface.is_empty() && sig.is_none() {
            return Err(pos.error("closure requires a local interface with a single 'call' method"));
        }
        if let Some(target) = literal.target.take() {
            let sig = sig.expect("named callback has a signature");
            if self.lookup(&target).is_some()
                || sig.params.iter().any(|p| p.name == target)
                || !self.functions.get(&target).is_some_and(|(types, result)| {
                    *result == sig.result && types.iter().eq(sig.params.iter().map(|p| &p.ty))
                })
            {
                return Err(pos.error(format!(
                    "expected a local function matching '{}' for '{target}'",
                    literal.interface
                )));
            }
            literal.args.clone_from(&sig.params);
            literal.result = sig.result.clone();
            let values = literal
                .args
                .iter()
                .map(|p| variable(&p.name, pos))
                .collect();
            literal.body.push(Stmt {
                pos,
                kind: Statement::Return(Expr {
                    pos,
                    kind: call(target, values),
                }),
            });
        }
        let prior_cells = self.cells.len();
        self.environments.push(Environment {
            boundary: self.scopes.len(),
            seen: HashSet::new(),
            fields: vec![],
            arguments: vec![],
        });
        self.function(&literal.args, &mut literal.body)?;
        let env = self.environments.pop().unwrap();
        // Generated methods are outside the module's second walk. Rewrite
        // their own captured parameters and locals before moving the body.
        if self.cells.len() != prior_cells {
            self.rewriting = true;
            self.function(&literal.args, &mut literal.body)?;
            self.rewriting = false;
        }
        args.values = env.arguments;
        literal.emit(class.into(), env.fields, &mut self.generated, self.parents);
        Ok(())
    }

    fn statement(&mut self, stmt: &mut Stmt) -> Result<()> {
        use Statement::*;
        let pos = stmt.pos;
        match &mut stmt.kind {
            Function(name, params, _, body) => {
                if !name.starts_with('#') {
                    self.function(params, body)?
                }
            }
            Define(p, mutable, rhs) => {
                if !self.rewriting
                    && p.ty == Type::Dynamic
                    && let Expression::Name(name) = &rhs.kind
                    && let Some((_, source)) = self.lookup(name)
                    && source.callback
                {
                    let ty = source.ty.clone();
                    let alias = self.scopes.last_mut().unwrap().get_mut(&p.name).unwrap();
                    alias.callback = true;
                    if !*mutable {
                        alias.ty = ty;
                    }
                }
                self.expr(rhs)?;
                if self.rewriting && self.cells.contains(&p.pos) {
                    let b = self.lookup(&p.name).unwrap().1;
                    p.ty = Type::Named(b.cell());
                    *mutable = false;
                    *rhs = cell_init(b, mem::replace(rhs, variable("", pos)));
                }
            }
            Assign(name, rhs) => {
                self.expr(rhs)?;
                if let Some(place) = self.access(name, pos, true)? {
                    let Expression::Property(target, name) = place.kind else {
                        unreachable!()
                    };
                    stmt.kind = AssignProperty {
                        target,
                        name,
                        access_pos: pos,
                        rhs: mem::replace(rhs, variable("", pos)),
                        update: None,
                    };
                }
            }
            DefinePattern(pattern, _, rhs) => {
                for b in &pattern.bindings {
                    if let Some(name) = &b.assignment_target
                        && self.access(name, b.pos, true)?.is_some()
                    {
                        return Err(b.pos.error(
                            "destructuring assignment to a captured variable is not supported",
                        ));
                    }
                }
                self.expr(rhs)?;
                // Defaults are expressions in the declaring scope. Visit
                // them on both the capture and the cell-rewriting passes.
                for default in pattern.defaults_mut() {
                    self.expr(default)?;
                }
            }
            AssignIndex {
                target, index, rhs, ..
            } => {
                self.expr(target)?;
                self.expr(index)?;
                self.expr(rhs)?;
            }
            AssignProperty { target, rhs, .. } => {
                self.expr(target)?;
                self.expr(rhs)?;
            }
            Return(e) | Throw(e) | Evaluate(e) => self.expr(e)?,
            Defer { call, .. } => {
                self.expr(call)?;
                if !matches!(call.kind, Expression::Call(..)) {
                    return Err(pos.error("defer requires a direct function call"));
                }
            }
            Print(values) => self.exprs(values)?,
            Block(body) => self.block(body)?,
            Try(a, b) => {
                self.block(a)?;
                self.block(b)?;
            }
            If(test, yes, no) => {
                self.expr(test)?;
                self.block(yes)?;
                self.block(no)?;
            }
            While(test, body) | DoWhile(test, body) => {
                self.expr(test)?;
                self.block(body)?;
            }
            Switch(test, arms) => {
                self.expr(test)?;
                for arm in arms {
                    if let Some(t) = &mut arm.test {
                        self.expr(t)?
                    }
                    self.block(&mut arm.body)?;
                }
            }
            For {
                init,
                test,
                step,
                body,
            } => {
                self.enter(
                    init.as_deref()
                        .map(std::slice::from_ref)
                        .unwrap_or_default(),
                );
                if let Some(s) = init {
                    self.statement(s)?;
                }
                self.expr(test)?;
                if let Some(s) = step {
                    self.statement(s)?;
                }
                self.block(body)?;
                self.scopes.pop();
            }
            ForIn {
                source, end, body, ..
            } => {
                self.expr(source)?;
                if let Some(e) = end {
                    self.expr(e)?;
                }
                self.block(body)?;
            }
            Break | Continue | StructDecl(..) => {}
        }
        Ok(())
    }

    fn exprs(&mut self, exprs: &mut [Expr]) -> Result<()> {
        for e in exprs {
            self.expr(e)?;
        }
        Ok(())
    }

    fn expr(&mut self, expr: &mut Expr) -> Result<()> {
        use Expression::*;
        let pos = expr.pos;
        match &mut expr.kind {
            Name(name) => {
                if let Some(value) = self.access(name, pos, false)? {
                    *expr = value;
                }
            }
            Literal(_) => {}
            Unary(_, e) | Property(e, _) => self.expr(e)?,
            ShortCircuit(_, a, b) | Binary(_, a, b) | Index(a, b) => {
                self.expr(a)?;
                self.expr(b)?;
            }
            Choose(t, a, b) => {
                self.expr(t)?;
                self.expr(a)?;
                self.expr(b)?;
            }
            Array(items) | Template(items) | Spread(_, items) => self.exprs(items)?,
            Record(_, fields) => {
                for f in fields {
                    self.expr(&mut f.value)?;
                }
            }
            Call(name, args) => {
                if let Some(literal) = self.sites.remove(name) {
                    return self.literal(name, args, literal);
                }
                if crate::value::closure_interface(name).is_some() {
                    return Ok(());
                }
                self.exprs(&mut args.values)?;
                if !self.rewriting
                    && let Some((level, b)) = self.lookup(name)
                {
                    if b.callback || (b.storage == Storage::Parameter && b.ty == Type::Dynamic) {
                        // Method calls have no spread form. Do not shift a
                        // positional spread mask onto the receiver.
                        if !args.spreads.is_empty() {
                            return Err(pos.error("argument spread requires a user function"));
                        }
                        let receiver = self
                            .access(name, pos, false)?
                            .unwrap_or_else(|| variable(name, pos));
                        args.values.insert(0, receiver);
                        let Call(_, args) = mem::replace(&mut expr.kind, Name(String::new()))
                        else {
                            unreachable!()
                        };
                        expr.kind = MethodCall {
                            method: "call".into(),
                            args,
                        };
                    } else if self.environments.last().is_some_and(|e| level < e.boundary)
                        && b.storage != Storage::Global
                    {
                        return Err(pos.error(format!(
                            "'{name}' is not a typed callback; use '.call(...)'"
                        )));
                    }
                }
            }
            MethodCall { args, .. } | Arithmetic(_, args) => self.exprs(&mut args.values)?,
        }
        Ok(())
    }
}

fn property(target: Expr, name: String) -> Expr {
    Expr {
        pos: target.pos,
        kind: Expression::Property(Box::new(target), name),
    }
}

fn cell_init(b: &Binding, value: Expr) -> Expr {
    Expr {
        pos: b.pos,
        kind: Expression::Record(
            RecordKind::Named(b.cell()),
            vec![FieldInit {
                name: "#value".into(),
                pos: b.pos,
                value,
            }],
        ),
    }
}

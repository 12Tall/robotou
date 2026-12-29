//! Source half of the trust boundary (`jx check --explain`). It is collected
//! before scoped borrows are lowered, so each `raw` access still names its
//! borrow. It says nothing about which library a build links: that belongs
//! to the separate build record.
use crate::lexer::Pos;
use crate::module::Module;
use crate::stdlib::{self, StandardModule};
use crate::syntax::{Expr, Expression as E, Param, Statement as S, Stmt};
use std::collections::{BTreeSet, HashMap};

#[derive(Default, Clone)]
pub(crate) struct Record {
    // Position, body name and description, in source order.
    pub sites: Vec<(Pos, String, String)>,
    pub kinds: BTreeSet<&'static str>,
}

const RAW: &str = "raw access";

enum Bound {
    Borrow(Pos, String),
    Param,
    Other,
}

struct Walk<'a> {
    // Local import name -> (module, exported name, boundary).
    services: HashMap<&'a str, (&'a str, &'a str, &'static str)>,
    scopes: Vec<HashMap<String, Bound>>,
    body: String,
    record: Record,
}

pub(crate) fn collect(module: &Module) -> Record {
    let mut services = HashMap::new();
    for import in &module.imports {
        let Some(target) = import.target.to_str() else {
            continue;
        };
        let name = target.strip_suffix("/builtins").unwrap_or(target);
        let builtins = match stdlib::lookup(name) {
            Some(StandardModule::Builtins(list) | StandardModule::Source(_, list)) => list,
            _ => continue,
        };
        for n in &import.names {
            if let Some(kind) = builtins
                .iter()
                .find(|b| b.name() == n.exported)
                .and_then(|b| b.trust())
            {
                services.insert(n.name.as_str(), (name, n.exported.as_str(), kind));
            }
        }
    }
    let mut walk = Walk {
        services,
        scopes: vec![HashMap::new()],
        body: "<module>".into(),
        record: Record::default(),
    };
    walk.block(&module.body);
    walk.record
        .sites
        .sort_by_key(|(pos, ..)| (pos.line, pos.col));
    walk.record
}

fn place(e: &Expr) -> String {
    match &e.kind {
        E::Name(n) => format!("'{n}'"),
        E::Index(base, i) if matches!(i.kind, E::Binary("#range", ..)) => {
            format!("a range of {}", place(base))
        }
        E::Index(base, _) => format!("an element of {}", place(base)),
        E::Property(base, f) => format!("field '{f}' of {}", place(base)),
        _ => "a value".into(),
    }
}

// The borrow name after `raw`, at its own position for reads and writes alike.
fn raw_name(e: &Expr) -> Option<(Pos, &str)> {
    match &e.kind {
        E::Unary("#raw", inner) => match &inner.kind {
            E::Name(n) => Some((inner.pos, n)),
            _ => None,
        },
        _ => None,
    }
}

impl Walk<'_> {
    fn site(&mut self, pos: Pos, kind: &'static str, text: String) {
        self.record.kinds.insert(kind);
        let body = self.body.trim_end_matches("#borrow").to_string();
        self.record.sites.push((pos, body, text));
    }

    fn bind(&mut self, name: &str, bound: Bound) {
        self.scopes.last_mut().unwrap().insert(name.into(), bound);
    }

    fn lookup(&self, name: &str) -> Option<&Bound> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }

    fn raw(&mut self, pos: Pos, name: &str, write: bool) {
        let source = match self.lookup(name) {
            Some(Bound::Borrow(at, place)) => format!(" through the borrow of {place} at {at}"),
            Some(Bound::Param) => {
                " through a borrowed parameter; the caller supplies the place".into()
            }
            _ => String::new(),
        };
        let access = if write { "write" } else { "read" };
        self.site(pos, RAW, format!("raw {access} of '{name}'{source}"));
    }

    // Standard functions are not values, so only a call can cross.
    fn service(&mut self, pos: Pos, name: &str) {
        if self.lookup(name).is_some() {
            return;
        }
        if let Some(&(module, exported, kind)) = self.services.get(name) {
            self.site(
                pos,
                kind,
                format!("calls {exported} from {module} ({kind})"),
            );
        }
    }

    fn scoped(&mut self, body: &[Stmt]) {
        self.scopes.push(HashMap::new());
        self.block(body);
        self.scopes.pop();
    }

    fn block(&mut self, body: &[Stmt]) {
        // Declarations are hoisted: a local function shadows an import even
        // when a call appears before it.
        for stmt in body {
            if let S::Function(name, ..) = &stmt.kind {
                self.bind(name, Bound::Other);
            }
        }
        for stmt in body {
            self.stmt(stmt);
        }
    }

    fn function(&mut self, name: &str, params: &[Param], body: &[Stmt]) {
        let outer = std::mem::replace(&mut self.body, name.into());
        self.scopes.push(HashMap::new());
        for p in params {
            if let Some(d) = &p.default {
                self.expr(d);
            }
            if let Some(pattern) = &p.pattern {
                for d in pattern.defaults() {
                    self.expr(d);
                }
                for b in &pattern.bindings {
                    self.bind(&b.name, Bound::Other);
                }
            }
            self.bind(&p.name, Bound::Param);
        }
        self.block(body);
        self.scopes.pop();
        self.body = outer;
    }

    fn stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            S::Define(var, _, init) => {
                self.expr(init);
                let bound = match &init.kind {
                    E::Unary("&", target) => Bound::Borrow(init.pos, place(target)),
                    _ => Bound::Other,
                };
                self.bind(&var.name, bound);
            }
            S::DefinePattern(pattern, _, init) => {
                self.expr(init);
                for d in pattern.defaults() {
                    self.expr(d);
                }
                for b in &pattern.bindings {
                    self.bind(&b.name, Bound::Other);
                }
            }
            S::Assign(_, e) | S::Throw(e) | S::Return(e) | S::Evaluate(e) => self.expr(e),
            S::AssignIndex {
                target, index, rhs, ..
            } => {
                match raw_name(target) {
                    Some((pos, name)) => self.raw(pos, name, true),
                    None => self.expr(target),
                }
                self.expr(index);
                self.expr(rhs);
            }
            S::AssignProperty { target, rhs, .. } => {
                self.expr(target);
                self.expr(rhs);
            }
            S::Function(name, params, _, body) => self.function(name, params, body),
            S::StructDecl(..) | S::Break | S::Continue => {}
            S::Block(body) => self.scoped(body),
            S::If(test, yes, no) => {
                self.expr(test);
                self.scoped(yes);
                self.scoped(no);
            }
            S::Try(body, handler) => {
                self.scoped(body);
                self.scoped(handler);
            }
            S::While(test, body) | S::DoWhile(test, body) => {
                self.expr(test);
                self.scoped(body);
            }
            S::Switch(value, arms) => {
                self.expr(value);
                for arm in arms {
                    if let Some(t) = &arm.test {
                        self.expr(t);
                    }
                    self.scoped(&arm.body);
                }
            }
            S::For {
                init,
                test,
                step,
                body,
            } => {
                self.scopes.push(HashMap::new());
                if let Some(s) = init {
                    self.stmt(s);
                }
                self.expr(test);
                if let Some(s) = step {
                    self.stmt(s);
                }
                self.scoped(body);
                self.scopes.pop();
            }
            S::ForIn {
                source, end, body, ..
            } => {
                self.expr(source);
                if let Some(e) = end {
                    self.expr(e);
                }
                self.scoped(body);
            }
            S::Print(values) => values.iter().for_each(|e| self.expr(e)),
            S::Defer { call, .. } => self.expr(call),
        }
    }

    fn expr(&mut self, e: &Expr) {
        match &e.kind {
            E::Literal(_) | E::Name(_) => {}
            E::Call(name, args) => {
                self.service(e.pos, name);
                args.values.iter().for_each(|v| self.expr(v));
            }
            E::Index(base, index) => {
                match raw_name(base) {
                    Some((pos, name)) => self.raw(pos, name, false),
                    None => self.expr(base),
                }
                self.expr(index);
            }
            E::Unary(_, x) | E::Property(x, _) => self.expr(x),
            E::Binary(_, a, b) | E::ShortCircuit(_, a, b) => {
                self.expr(a);
                self.expr(b);
            }
            E::Choose(a, b, c) => {
                self.expr(a);
                self.expr(b);
                self.expr(c);
            }
            E::Arithmetic(_, args) | E::MethodCall { args, .. } => {
                args.values.iter().for_each(|v| self.expr(v));
            }
            E::Spread(_, values) | E::Template(values) | E::Array(values) => {
                values.iter().for_each(|v| self.expr(v));
            }
            E::Record(_, fields) => fields.iter().for_each(|f| self.expr(&f.value)),
        }
    }
}

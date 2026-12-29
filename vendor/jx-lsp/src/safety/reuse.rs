//! Keys for reusing standalone results of unchanged functions in an edited
//! language-server file (RS-3b).
//!
//! A standalone result depends on the function's own tokens, on every
//! function the analysis may consult from it and on the rest of the module.
//! Self-contained functions and class methods are items of their own; all
//! other items and the dependency fingerprint form one shared part of every
//! key. The analysis only consults functions named in a lowered body: calls,
//! method calls (on any class), operator methods and function values.
//! Lowering may inline a callee, so the words of an item's tokens also
//! count. A shared item that declares functions is a node too, reached by
//! the names it declares; generated declarations with no such owner are
//! reachable from every function.
use super::*;
use crate::syntax::{Expression as E, Shape};
use std::hash::{DefaultHasher, Hash, Hasher};

/// One key per function of `module` in id order.
pub(super) fn keys(
    program: &Program,
    m: &Module,
    module: usize,
    (shape, flags): &(Shape, u8),
    print: u64,
) -> Vec<u64> {
    // Every item is a node. Own items by full name; items that declare
    // functions own what they declare, such as a class its constructor and
    // bridges. Method items are also found by method name.
    let mut owners: HashMap<&str, usize> = HashMap::new();
    let mut names: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, item) in shape.items.iter().enumerate() {
        let declared = item.name.iter().chain(item.declares.iter().flatten());
        for name in declared {
            owners.entry(name).or_insert(i);
            names.entry(name).or_default().push(i);
            if item.name.is_some()
                && let Some((_, method)) = name.strip_prefix('#').and_then(|n| n.split_once('.'))
            {
                names.entry(method).or_default().push(i);
            }
        }
    }
    let own = m.path.as_deref();
    let mut shared = DefaultHasher::new();
    (print, flags, m.loans.nullable.digest).hash(&mut shared);
    for item in shape.items.iter().filter(|item| item.name.is_none()) {
        item.print.hash(&mut shared);
    }
    // Inheritance records these in no particular order.
    let mut hidden: Vec<_> = m.hidden.iter().collect();
    hidden.sort_unstable();
    for (alias, path, name) in hidden {
        (alias, path, name).hash(&mut shared);
        if Some(path.as_path()) == own
            && let Some(&i) = owners.get(name.as_str())
        {
            names.entry(alias).or_default().push(i);
        }
    }
    // The node a lowered function comes from: its own item, or the item
    // declaring it or its class.
    let owner = |name: &str| {
        let name = name.trim_end_matches("#borrow");
        owners.get(name).copied().or_else(|| {
            let class = name.strip_prefix('#')?.split_once('.')?.0;
            owners.get(class).copied()
        })
    };
    let calls = |list: &mut dyn Iterator<Item = &str>| -> Vec<usize> {
        let found = list.filter_map(|n| names.get(n.trim_end_matches("#borrow")));
        found.flatten().copied().collect()
    };
    let mut edges: Vec<Vec<usize>> = shape
        .items
        .iter()
        .map(|item| calls(&mut item.words.iter().map(String::as_str)))
        .collect();
    let functions: Vec<_> = program
        .functions
        .iter()
        .filter(|f| f.module == module)
        .collect();
    let mut roots = vec![];
    for f in &functions {
        let mut called = vec![];
        params(f.params, &mut called);
        block(f.body, &mut called);
        let targets = calls(&mut called.into_iter());
        match owner(f.name) {
            Some(i) => edges[i].extend(targets),
            None => roots.extend(targets),
        }
        if shape
            .items
            .get(owner(f.name).unwrap_or(usize::MAX))
            .is_none_or(|i| i.name.is_none())
        {
            // Generated: its body comes from shared items.
            f.name.hash(&mut shared);
        }
    }
    let shared = shared.finish();
    let mut common = vec![false; shape.items.len()];
    reach(&edges, roots, &mut common);
    let mut seen: HashMap<&str, usize> = HashMap::new();
    functions
        .iter()
        .map(|f| {
            let nth = seen.entry(f.name).or_default();
            *nth += 1;
            let mut set = common.clone();
            if let Some(i) = owner(f.name) {
                reach(&edges, vec![i], &mut set);
            }
            // Analysis order follows declaration order, so keep the relative
            // order of reachable items and shared ones; own items that cannot
            // be reached are left out entirely. Shared items are in `shared`.
            let mut key = DefaultHasher::new();
            (shared, f.name, *nth).hash(&mut key);
            for (i, item) in shape.items.iter().enumerate() {
                match &item.name {
                    None => 0u8.hash(&mut key),
                    Some(name) if set[i] => (1u8, name, item.print).hash(&mut key),
                    Some(_) => {}
                }
            }
            key.finish()
        })
        .collect()
}

fn reach(edges: &[Vec<usize>], mut work: Vec<usize>, set: &mut [bool]) {
    while let Some(i) = work.pop() {
        if !std::mem::replace(&mut set[i], true) {
            work.extend(edges[i].iter().copied().filter(|&j| !set[j]));
        }
    }
}

fn params<'a>(params: &'a [Param], out: &mut Vec<&'a str>) {
    for p in params {
        if let Some(default) = &p.default {
            expr(default, out);
        }
        if let Some(pattern) = &p.pattern {
            pattern.defaults().for_each(|e| expr(e, out));
        }
    }
}

fn block<'a>(body: &'a [Stmt], out: &mut Vec<&'a str>) {
    for s in body {
        stmt(s, out);
    }
}

fn stmt<'a>(s: &'a Stmt, out: &mut Vec<&'a str>) {
    match &s.kind {
        Statement::Define(p, _, e) => {
            params(std::slice::from_ref(p), out);
            expr(e, out);
        }
        Statement::DefinePattern(pattern, _, e) => {
            pattern.defaults().for_each(|d| expr(d, out));
            expr(e, out);
        }
        Statement::Assign(_, e)
        | Statement::Throw(e)
        | Statement::Return(e)
        | Statement::Evaluate(e) => expr(e, out),
        Statement::AssignIndex {
            target, index, rhs, ..
        } => {
            expr(target, out);
            expr(index, out);
            expr(rhs, out);
        }
        Statement::AssignProperty { target, rhs, .. } => {
            expr(target, out);
            expr(rhs, out);
        }
        Statement::Function(_, ps, _, body) => {
            params(ps, out);
            block(body, out);
        }
        Statement::StructDecl(..) | Statement::Break | Statement::Continue => {}
        Statement::Block(body) => block(body, out),
        Statement::Try(a, b) => {
            block(a, out);
            block(b, out);
        }
        Statement::If(e, a, b) => {
            expr(e, out);
            block(a, out);
            block(b, out);
        }
        Statement::While(e, body) | Statement::DoWhile(e, body) => {
            expr(e, out);
            block(body, out);
        }
        Statement::Switch(e, arms) => {
            expr(e, out);
            for arm in arms {
                if let Some(test) = &arm.test {
                    expr(test, out);
                }
                block(&arm.body, out);
            }
        }
        Statement::For {
            init,
            test,
            step,
            body,
        } => {
            if let Some(s) = init {
                stmt(s, out);
            }
            expr(test, out);
            if let Some(s) = step {
                stmt(s, out);
            }
            block(body, out);
        }
        Statement::ForIn {
            source, end, body, ..
        } => {
            expr(source, out);
            if let Some(e) = end {
                expr(e, out);
            }
            block(body, out);
        }
        Statement::Print(values) => values.iter().for_each(|e| expr(e, out)),
        Statement::Defer { call, .. } => expr(call, out),
    }
}

fn expr<'a>(e: &'a Expr, out: &mut Vec<&'a str>) {
    match &e.kind {
        E::Literal(_) => {}
        E::Name(name) => out.push(name),
        E::Call(name, args) | E::MethodCall { method: name, args } => {
            out.push(name);
            args.values.iter().for_each(|v| expr(v, out));
        }
        E::Arithmetic(op, args) => {
            if let Some(method) = crate::syntax::infix_method(op) {
                out.push(method);
            }
            args.values.iter().for_each(|v| expr(v, out));
        }
        E::Unary(_, x) | E::Property(x, _) => expr(x, out),
        E::Index(a, b) | E::Binary(_, a, b) | E::ShortCircuit(_, a, b) => {
            expr(a, out);
            expr(b, out);
        }
        E::Choose(a, b, c) => {
            expr(a, out);
            expr(b, out);
            expr(c, out);
        }
        E::Spread(_, values) | E::Template(values) | E::Array(values) => {
            values.iter().for_each(|v| expr(v, out));
        }
        E::Record(_, fields) => fields.iter().for_each(|f| expr(&f.value, out)),
    }
}

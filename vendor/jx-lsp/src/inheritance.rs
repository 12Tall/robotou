//! Shared class linking. Backends see ordinary record layouts and constructors;
//! method bodies remain in their defining module and are never copied.
mod composition;
mod interfaces;
use crate::lexer::{Pos, Result};
use crate::module::{Module, ModuleError, ModuleGraph, ModuleResult};
use crate::syntax::{
    CallArgs, Expr, Expression, FieldDecl, FieldInit, NESTING_LIMIT, Param, Parent, RecordDecl,
    RecordKind, Statement, Stmt, bind_named, lower_derived,
};
use crate::value::{Type, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

// The path distinguishes unrelated types with the same name. An empty path
// identifies the persistent REPL namespace. Imports retain their original path.
type Origin = (PathBuf, String);
#[derive(Default)]
pub struct Classes {
    classes: HashMap<String, Rc<Class>>,
    interfaces: HashMap<String, Rc<interfaces::Interface>>,
    types: HashSet<String>,
    aliases: HashMap<String, Origin>,
}

impl Classes {
    pub fn extend(&mut self, other: Self) {
        self.classes.extend(other.classes);
        self.interfaces.extend(other.interfaces);
        self.types.extend(other.types);
        self.aliases.extend(other.aliases);
    }

    pub fn remove(&mut self, name: &str) {
        self.classes.remove(name);
        self.interfaces.remove(name);
        self.types.remove(name);
        self.aliases.remove(name);
    }
}

struct Class {
    path: Rc<Path>,
    depth: usize,
    fields: Vec<FieldDecl>,
    params: Vec<Param>,
    methods: HashMap<String, Rc<Signature>>,
    // Bind free names in inherited defaults and types to their original
    // module, even when that module did not export them.
    origins: HashMap<String, Origin>,
}

struct Signature {
    params: Vec<(String, Annotation)>,
    required: usize,
    result: Annotation,
    literal: Type,
    unit: bool,
    returns_value: bool,
}

// Preserve the defining module of nominal annotations when a derived method
// omits a type, or uses a differently spelled alias for the same type.
#[derive(Clone, PartialEq)]
struct Annotation {
    ty: Type,
    module: Option<PathBuf>,
}

struct Names<'a> {
    path: &'a Path,
    session: Option<&'a Classes>,
    aliases: &'a mut HashMap<String, Origin>,
    builtin_conversions: HashSet<&'static str>,
}

impl Names<'_> {
    fn origin(&self, name: &str) -> Origin {
        self.aliases
            .get(name)
            .or_else(|| self.session?.aliases.get(name))
            .cloned()
            .unwrap_or_else(|| (self.path.to_owned(), name.to_owned()))
    }

    fn annotation(&self, ty: &Type) -> Annotation {
        let mut ty = ty.clone();
        let mut module = None;
        map_type(&mut ty, |n| {
            let (path, original) = self.origin(n);
            *n = original;
            module = Some(path);
        });
        Annotation { ty, module }
    }

    fn bind(&mut self, class: &str, target: &Origin, capture: bool) -> String {
        if target.0 == self.path && !capture {
            return target.1.clone();
        }
        // A local field or parameter may shadow a module name. Never choose
        // an arbitrary public alias as that could change lexical binding.
        if let Some((name, _)) = self
            .aliases
            .iter()
            .find(|(n, t)| n.starts_with('#') && *t == target)
        {
            return name.clone();
        }
        let name = format!("#inherited:{class}:{}", self.aliases.len());
        self.aliases.insert(name.clone(), target.clone());
        name
    }

    fn inherit(&mut self, class: &str, ty: &mut Type, parent: &Annotation) -> bool {
        if !known(&parent.ty) {
            return true;
        }
        if known(ty) {
            return self.annotation(ty) == *parent;
        }
        *ty = parent.ty.clone();
        if let Some(path) = &parent.module {
            map_type(ty, |n| {
                *n = self.bind(class, &(path.clone(), n.clone()), false)
            });
        }
        true
    }
}

pub fn link_graph(graph: &mut ModuleGraph) -> ModuleResult<()> {
    link_all(graph).map(drop)
}

// Checked file execution borrows the complete linked graph for analysis
// before the VM consumes its AST. Keep the corresponding namespaces so the
// VM does not expand constructors or install interface bridges twice.
pub(crate) fn link_all(graph: &mut ModuleGraph) -> ModuleResult<Vec<Classes>> {
    let mut loaded = HashMap::new();
    let mut indexed = Vec::with_capacity(graph.modules.len());
    for module in &mut graph.modules {
        let classes = crate::recover::checked_link(module, None, true, |module| {
            link(
                module,
                None,
                |_| false,
                |path| loaded.get(path).map(|&i| &indexed[i]),
            )
        })?;
        if let Some(path) = &module.path {
            loaded.insert(path.clone(), indexed.len());
        }
        indexed.push(classes);
    }
    Ok(indexed)
}

pub fn link<'a>(
    module: &mut Module,
    session: Option<&Classes>,
    session_contains: impl Fn(&str) -> bool,
    lookup: impl Fn(&Path) -> Option<&'a Classes>,
) -> ModuleResult<Classes> {
    let mut scope = Classes::default();
    for import in &module.imports {
        for item in &import.names {
            scope.aliases.insert(
                item.name.clone(),
                (import.target.clone(), item.exported.clone()),
            );
            if let Some(dependency) = lookup(&import.target) {
                if let Some(class) = dependency.classes.get(&item.exported) {
                    scope.classes.insert(item.name.clone(), class.clone());
                }
                if let Some(interface) = dependency.interfaces.get(&item.exported) {
                    scope
                        .interfaces
                        .insert(item.name.clone(), interface.clone());
                }
                if dependency.types.contains(&item.exported) {
                    scope.types.insert(item.name.clone());
                }
            }
        }
    }
    // Keep original declaration order for initialization. Only the layouts
    // need a parent-first order, including when a parent is declared later.
    let mut indices = HashMap::new();
    let mut order = Vec::new();
    for (i, stmt) in module.body.iter().enumerate() {
        if let Statement::StructDecl(name, _, kind) = &stmt.kind {
            scope.types.insert(name.clone());
            if *kind == RecordDecl::Class {
                indices.insert(name.clone(), i);
                order.push(name.clone());
            }
        }
    }
    // A subclass can shadow a conversion that was builtin at the point
    // where the inherited default was declared.
    let mut builtin_conversions = HashSet::new();
    if !order.is_empty() {
        builtin_conversions.extend(
            std::iter::once("String")
                .chain(Type::NUMERIC_CONVERSIONS)
                .filter(|name| !session_contains(name) && !scope.aliases.contains_key(*name)),
        );
        for stmt in &module.body {
            for name in stmt.kind.declared_names() {
                builtin_conversions.remove(name);
            }
        }
    }
    let mut names = Names {
        path: module.path.as_deref().unwrap_or(Path::new("")),
        session,
        builtin_conversions,
        aliases: &mut scope.aliases,
    };
    interfaces::declare(module, &names, &scope.types, &mut scope.interfaces)
        .map_err(|e| ModuleError::new(&module.source, e))?;
    let contracts = interfaces::classify(
        &mut module.parents,
        &mut module.implements,
        &order,
        &scope.interfaces,
        session,
    )
    .map_err(|e| ModuleError::new(&module.source, e))?;
    let mut generated = Vec::new();
    let located = |p: Pos, msg: String| ModuleError::new(&module.source, p.error(msg));
    let order =
        composition::link_order(module, &order).map_err(|e| ModuleError::new(&module.source, e))?;
    for child in order {
        let parent = if let Some(p) = module.parents.get(&child) {
            let base = scope
                .classes
                .get(&p.name)
                .or_else(|| session?.classes.get(&p.name))
                .ok_or_else(|| located(p.pos, format!("'{}' is not a parent class", p.name)))?;
            if base.depth >= NESTING_LIMIT {
                return Err(located(
                    p.pos,
                    format!("inheritance depth exceeds {NESTING_LIMIT} classes"),
                ));
            }
            Some((p, base.as_ref()))
        } else {
            None
        };
        let i = indices[&child];
        let end = module.body[i + 2..]
            .iter()
            .take_while(|s| matches!(&s.kind, Statement::Function(n, ..) if n.starts_with('#')))
            .count()
            + i
            + 2;
        let plan = module
            .components
            .get_mut(&child)
            .map(|components| {
                components.layer = parent.map_or(0, |(_, base)| base.depth);
                composition::Plan::prepare(
                    &child,
                    components,
                    &module.body[i + 1],
                    &scope.classes,
                    &mut names,
                    parent.map(|(_, c)| c),
                )
            })
            .transpose()
            .map_err(|e| ModuleError::new(&module.source, e))?;
        let mut forwards = HashMap::new();
        let class = link_class(
            &mut module.body[i..end],
            parent,
            &mut names,
            contracts.get(&child),
            &mut generated,
            plan,
            &mut forwards,
        )
        .map_err(|e| ModuleError::new(&module.source, e))?;
        if !forwards.is_empty() {
            module.forwards.insert(child.clone(), forwards);
        }
        scope.classes.insert(child, Rc::new(class));
    }
    // A bridge places a contract on a previously unannotated inherited body;
    // it is not a source-level override with an independent result layout.
    for stmt in generated {
        let Statement::Function(hidden, ..) = &stmt.kind else {
            unreachable!()
        };
        let (class, method) = hidden.strip_prefix('#').unwrap().split_once('.').unwrap();
        if let Some(parent) = module.parents.get_mut(class) {
            parent.bridges.insert(method.into());
        }
        module.body.push(stmt);
    }
    for (alias, (path, original)) in &scope.aliases {
        if alias.starts_with('#') {
            module
                .hidden
                .push((alias.clone(), path.clone(), original.clone()));
        }
    }
    Ok(scope)
}

// Class annotations contain a single nominal leaf at most, possibly wrapped
// in nested arrays. Never compare source spellings across modules.
fn map_type(ty: &mut Type, mut f: impl FnMut(&mut String)) {
    let mut leaf = ty;
    while let Type::Array(inner, _) | Type::DynArray(inner) = leaf {
        leaf = inner;
    }
    if let Type::Named(name) = leaf {
        f(name);
    }
}

fn known(ty: &Type) -> bool {
    *ty != Type::Dynamic
}

fn conflict(a: &Type, b: &Type) -> bool {
    known(a) && known(b) && a != b
}

// Catch direct literal contradictions even if a method is never called. More
// involved unannotated expressions are checked during specialization.
fn simple_result(result: &Type, body: &[Stmt]) -> Type {
    if *result == Type::Dynamic
        && let [
            Stmt {
                kind: Statement::Return(e),
                ..
            },
        ] = body
    {
        return match &e.kind {
            Expression::Literal(Value::Int(_)) => Type::I32,
            Expression::Literal(Value::Long(_)) => Type::I64,
            Expression::Literal(Value::ULong(_)) => Type::U64,
            Expression::Literal(Value::Bool(_)) => Type::Bool,
            Expression::Literal(Value::Text(_)) | Expression::Template(_) => Type::String,
            _ => Type::Dynamic,
        };
    }
    match result {
        Type::I32 | Type::I64 | Type::U64 | Type::Bool | Type::String => result.clone(),
        _ => Type::Dynamic,
    }
}

fn link_class(
    statements: &mut [Stmt],
    parent: Option<(&Parent, &Class)>,
    names: &mut Names<'_>,
    contracts: Option<&interfaces::Contracts>,
    generated: &mut Vec<Stmt>,
    plan: Option<composition::Plan>,
    forwards: &mut HashMap<String, String>,
) -> Result<Class> {
    let [decl, ctor, methods @ ..] = statements else {
        unreachable!()
    };
    let Statement::StructDecl(class, fields, _) = &mut decl.kind else {
        unreachable!()
    };
    let Statement::Function(_, params, _, body) = &mut ctor.kind else {
        unreachable!()
    };
    let mut signatures = HashMap::new();
    if let Some((p, base)) = parent {
        signatures.clone_from(&base.methods);
        expand_constructor(class, fields, params, body, p, base, names)?;
    }
    for stmt in methods.iter_mut() {
        if let Some(plan) = &plan {
            plan.normalize_unit_call(stmt);
        }
        if let Some(contracts) = contracts {
            contracts.constrain(class, stmt, names)?;
        }
        let Statement::Function(hidden, args, result, method_body) = &mut stmt.kind else {
            unreachable!()
        };
        let (_, name) = hidden.split_once('.').unwrap();
        let args = &mut args[1..];
        let literal = simple_result(result, method_body);
        let mut unit = !known(result);
        let mut empty_return = false;
        crate::syntax::visit_returns(method_body, &mut |e| {
            let empty = matches!(e.kind, Expression::Literal(Value::Null));
            unit &= empty;
            empty_return |= empty && !matches!(result, Type::Nullable(_));
        });
        if let Some((p, _)) = parent {
            if fields.iter().any(|f| f.name == name) {
                return Err(stmt
                    .pos
                    .error(format!("method '{name}' conflicts with an inherited field")));
            }
            if let Some(previous) = signatures.get(name) {
                if previous.unit != unit
                    || previous.params.len() != args.len()
                    || previous.required != Param::required_count(args)
                    || previous
                        .params
                        .iter()
                        .zip(args.iter_mut())
                        .any(|((n, ty), arg)| {
                            n != &arg.name || !names.inherit(class, &mut arg.ty, ty)
                        })
                    || !names.inherit(class, result, &previous.result)
                    || conflict(&previous.literal, &literal)
                    || (known(result)
                        && (empty_return || !crate::syntax::returns_on_all_paths(method_body)))
                {
                    return Err(stmt
                        .pos
                        .error(format!("override signature mismatch for method '{name}'")));
                }
            } else if let Some(pos) = p.overrides.get(name) {
                return Err(pos.error(format!("cannot override '{name}': no such parent method")));
            }
        }
        let sig = Signature {
            params: args
                .iter()
                .map(|a| (a.name.clone(), names.annotation(&a.ty)))
                .collect(),
            required: Param::required_count(args),
            result: names.annotation(result),
            literal: simple_result(result, method_body),
            unit,
            returns_value: !empty_return && crate::syntax::returns_on_all_paths(method_body),
        };
        signatures.insert(name.to_owned(), Rc::new(sig));
    }
    let mut depth = parent.map_or(1, |(_, b)| b.depth + 1);
    let composition = plan.as_ref().map(|p| p.declaration);
    if let Some(plan) = plan {
        depth = depth.max(plan.depth);
        plan.install(fields, body, methods, &mut signatures, forwards)?;
    }
    let standalone = contracts.and_then(|c| c.standalone.as_ref());
    if let Some(header) = standalone
        && let Some((_, pos)) = header.overrides.iter().min_by_key(|(_, p)| (p.line, p.col))
    {
        return Err(pos.error("'override' requires a parent class"));
    }
    if let Some(c) = contracts {
        c.complete(class, &mut signatures, names, generated, forwards)?;
    }
    let header = parent.map(|(p, _)| p).or(standalone);
    // Closure conversion already resolved every capture. A bare call() in a
    // closure refers to the lexical function, never to the generated method.
    if (header.is_some() || composition.is_some())
        && crate::value::closure_interface(class).is_none()
    {
        let mut members: HashSet<_> = signatures.keys().cloned().collect();
        if let Some((_, base)) = parent {
            members.extend(base.methods.keys().map(|n| format!("#super.{n}")));
        }
        lower_derived(methods, fields, &members, header, composition)?;
    }
    let mut class = Class {
        path: Rc::from(names.path),
        depth,
        fields: fields.clone(),
        params: params.clone(),
        methods: signatures,
        origins: HashMap::new(),
    };
    let mut remember = |name: &mut String, lexical: bool| {
        if lexical && names.builtin_conversions.contains(name.as_str()) {
            name.insert(0, '#');
        } else if name != "#String"
            && !(name.starts_with('#') && Type::numeric_target(name).is_some())
        {
            class.origins.insert(name.clone(), names.origin(name));
        }
    };
    visit_references(&mut class.fields, &mut class.params, &mut remember);
    Ok(class)
}

// Defaults have no nested declarations. Parameter references (including TDZ
// reads) belong to the constructor, while all other names are lexical.
fn visit_references(
    fields: &mut [FieldDecl],
    params: &mut [Param],
    visit: &mut impl FnMut(&mut String, bool),
) {
    for field in fields {
        map_type(&mut field.ty, |n| visit(n, false));
    }
    let bound: HashSet<_> = params.iter().map(|p| p.name.clone()).collect();
    let mut work = Vec::new();
    for param in params {
        map_type(&mut param.ty, |n| visit(n, false));
        if let Some(default) = &mut param.default {
            work.push(default.as_mut());
        }
    }
    visit_expressions(work, &mut |name, lexical| {
        if !lexical || !bound.contains(name) {
            visit(name, lexical);
        }
    });
}

fn visit_expressions(mut work: Vec<&mut Expr>, visit: &mut impl FnMut(&mut String, bool)) {
    while let Some(expr) = work.pop() {
        use Expression::*;
        match &mut expr.kind {
            Literal(_) => (),
            Name(n) => visit(n, true),
            Call(n, args) => {
                visit(n, true);
                work.extend(&mut args.values);
            }
            MethodCall { args, .. } | Arithmetic(_, args) => work.extend(&mut args.values),
            Unary(_, e) | Property(e, _) => work.push(e),
            ShortCircuit(_, a, b) | Binary(_, a, b) | Index(a, b) => {
                work.push(a);
                work.push(b);
            }
            Choose(a, b, c) => {
                work.push(a);
                work.push(b);
                work.push(c);
            }
            Template(items) | Array(items) | Spread(_, items) => work.extend(items),
            Record(kind, fields) => {
                if let RecordKind::Named(n) = kind {
                    visit(n, false);
                }
                work.extend(fields.iter_mut().map(|f| &mut f.value));
            }
        }
    }
}

fn expand_constructor(
    class: &str,
    fields: &mut Vec<FieldDecl>,
    params: &mut Vec<Param>,
    body: &mut Vec<Stmt>,
    p: &Parent,
    base: &Class,
    names: &mut Names<'_>,
) -> Result<()> {
    let mut inherited = base.fields.clone();
    let mut inherited_params = if p.args.is_some() {
        Vec::new()
    } else {
        base.params.clone()
    };
    if base.path.as_ref() != names.path {
        for param in &mut inherited_params {
            if param.default.is_some() && param.default_source.is_none() {
                param.default_source = Some(base.path.clone());
            }
        }
    }
    let bound: HashSet<_> = params
        .iter()
        .chain(&base.params)
        .map(|p| p.name.as_str())
        .collect();
    visit_references(
        &mut inherited,
        &mut inherited_params,
        &mut |name, lexical| {
            if let Some(target) = base.origins.get(name) {
                *name = names.bind(class, target, lexical && bound.contains(target.1.as_str()));
            }
        },
    );
    let pos = p.pos;
    let mut forwarded = HashSet::new();
    let args = if let Some(args) = &p.args {
        let names: Vec<_> = base.params.iter().map(|a| a.name.clone()).collect();
        let slots = bind_named(
            &p.name,
            &names,
            Param::required_count(&base.params),
            args.values.len(),
            &args.named,
            pos,
        )?;
        for (arg, slot) in args.values.iter().zip(slots) {
            if let Expression::Name(n) = &arg.kind
                && n == &names[slot]
            {
                forwarded.insert(n.clone());
            }
        }
        args.clone()
    } else {
        let values = inherited_params
            .iter()
            .map(|x| x.pattern_source())
            .collect();
        let required = Param::required_count(&inherited_params);
        let defaults = inherited_params.split_off(required);
        let own_defaults = params.split_off(Param::required_count(params));
        inherited_params.append(params);
        inherited_params.extend(defaults);
        inherited_params.extend(own_defaults);
        *params = inherited_params;
        CallArgs {
            spreads: Vec::new(),
            values,
            named: Vec::new(),
        }
    };
    let mut inits = Vec::new();
    for field in &inherited {
        inits.push(FieldInit {
            name: field.name.clone(),
            pos,
            value: Expr {
                pos,
                kind: Expression::Property(
                    Box::new(Expr {
                        pos,
                        kind: Expression::Name("#parent".into()),
                    }),
                    field.name.clone(),
                ),
            },
        });
    }
    for field in fields.drain(..) {
        if let Some(original) = inherited.iter().find(|f| f.name == field.name) {
            if !forwarded.contains(&field.name) {
                return Err(field
                    .pos
                    .error(format!("duplicate inherited field '{}'", field.name)));
            }
            if known(&original.ty)
                && known(&field.ty)
                && names.annotation(&original.ty) != names.annotation(&field.ty)
            {
                return Err(field
                    .pos
                    .error(format!("incompatible forwarded field '{}'", field.name)));
            }
            continue;
        }
        if base.methods.contains_key(&field.name) {
            return Err(field.pos.error(format!(
                "field '{}' conflicts with an inherited method",
                field.name
            )));
        }
        inits.push(FieldInit {
            name: field.name.clone(),
            pos: field.pos,
            value: Expr {
                pos: field.pos,
                kind: Expression::Name(field.name.clone()),
            },
        });
        inherited.push(field);
    }
    *fields = inherited;
    let constructor = if params.iter().any(|a| a.name == p.name) {
        names.bind(class, &names.origin(&p.name), true)
    } else {
        p.name.clone()
    };
    // A single constructor call preserves explicit argument order, private
    // defaults and multilevel forwarding. Only the fields (not a parent object)
    // become part of the instance; reference-valued fields keep their identity.
    *body = vec![
        Stmt {
            pos,
            kind: Statement::Define(
                Param {
                    rest: false,
                    name: "#parent".into(),
                    ty: Type::Dynamic,
                    pos,
                    default: None,
                    default_source: None,
                    pattern: None,
                },
                false,
                Expr {
                    pos,
                    kind: Expression::Call(constructor, Box::new(args)),
                },
            ),
        },
        Stmt {
            pos,
            kind: Statement::Return(Expr {
                pos,
                kind: Expression::Record(RecordKind::Named(class.into()), inits),
            }),
        },
    ];
    Ok(())
}

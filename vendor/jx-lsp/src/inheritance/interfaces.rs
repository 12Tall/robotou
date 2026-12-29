//! Resolve nominal interface lists and bind contracts before either backend
//! examines the method body. Interface names never become constructor calls.
use super::*;

pub(super) struct Interface {
    origin: Origin,
    methods: Vec<(String, Rc<Signature>)>,
}

fn validate(
    mut ty: &Type,
    pos: Pos,
    types: &HashSet<String>,
    session: Option<&Classes>,
) -> Result<()> {
    while let Type::Array(inner, _) | Type::DynArray(inner) = ty {
        ty = inner;
    }
    if let Type::Named(n) = ty
        && !types.contains(n)
        && !session.is_some_and(|s| s.types.contains(n))
    {
        return Err(pos.error(format!("unknown type '{n}'")));
    }
    Ok(())
}

pub(super) fn declare(
    module: &Module,
    names: &Names,
    types: &HashSet<String>,
    interfaces: &mut HashMap<String, Rc<Interface>>,
) -> Result<()> {
    if module.interfaces.is_empty() {
        return Ok(());
    }
    // Visit declarations in source order, even for unused contracts. A type
    // may refer to another interface or class declared later in the module.
    for stmt in &module.body {
        let Statement::StructDecl(name, _, RecordDecl::Interface) = &stmt.kind else {
            continue;
        };
        let mut methods = Vec::new();
        for method in &module.interfaces[name] {
            for p in &method.params {
                validate(&p.ty, p.pos, types, names.session)?;
            }
            validate(&method.result, method.pos, types, names.session)?;
            methods.push((
                method.name.clone(),
                Rc::new(Signature {
                    params: method
                        .params
                        .iter()
                        .map(|p| (p.name.clone(), names.annotation(&p.ty)))
                        .collect(),
                    required: method.params.len(),
                    result: names.annotation(&method.result),
                    literal: Type::Dynamic,
                    unit: false,
                    returns_value: true,
                }),
            ));
        }
        interfaces.insert(
            name.clone(),
            Rc::new(Interface {
                origin: names.origin(name),
                methods,
            }),
        );
    }
    Ok(())
}

struct Requirement {
    interface: String,
    pos: Pos,
    signature: Rc<Signature>,
}

#[derive(Default)]
pub(super) struct Contracts {
    // Index by name, but retain source order for missing-method diagnostics.
    by_name: HashMap<String, Requirement>,
    order: Vec<String>,
    // A class with only interfaces has no parent edge. Its method bodies
    // still need the same deferred lexical resolution as a derived class.
    pub(super) standalone: Option<Parent>,
}

pub(super) fn classify(
    parents: &mut HashMap<String, Parent>,
    implements: &mut HashMap<String, Vec<(String, Pos)>>,
    order: &[String],
    interfaces: &HashMap<String, Rc<Interface>>,
    session: Option<&Classes>,
) -> Result<HashMap<String, Contracts>> {
    let mut contracts = HashMap::new();
    for child in order {
        let Some(mut header) = parents.remove(child) else {
            continue;
        };
        let others = std::mem::take(&mut header.others);
        let mut parent = None;
        let mut seen = HashSet::new();
        let mut contract = Contracts::default();
        let mut direct = Vec::new();
        for (index, (name, pos)) in std::iter::once((header.name.clone(), header.pos))
            .chain(others)
            .enumerate()
        {
            let Some(interface) = interfaces
                .get(&name)
                .or_else(|| session?.interfaces.get(&name))
            else {
                if parent.replace((name, pos)).is_some() {
                    return Err(pos.error("a class can have only one parent class"));
                }
                continue;
            };
            if index == 0 && header.args.is_some() {
                return Err(pos.error(format!("interface '{name}' has no constructor")));
            }
            if !seen.insert(&interface.origin) {
                return Err(pos.error(format!("duplicate interface '{name}'")));
            }
            for (method, signature) in &interface.methods {
                if let Some(prev) = contract.by_name.get(method) {
                    if signature.params != prev.signature.params
                        || signature.result != prev.signature.result
                    {
                        return Err(pos.error(format!("incompatible interface signatures for method '{method}' in '{}' and '{name}'", prev.interface)));
                    }
                    continue;
                }
                contract.order.push(method.clone());
                contract.by_name.insert(
                    method.clone(),
                    Requirement {
                        interface: name.clone(),
                        pos,
                        signature: signature.clone(),
                    },
                );
            }
            direct.push((name, pos));
        }
        if let Some((name, pos)) = parent {
            header.name = name;
            header.pos = pos;
            parents.insert(child.clone(), header);
        } else {
            contract.standalone = Some(header);
        }
        if !direct.is_empty() {
            implements.insert(child.clone(), direct);
            contracts.insert(child.clone(), contract);
        }
    }
    Ok(contracts)
}

impl Contracts {
    pub(super) fn constrain(&self, class: &str, stmt: &mut Stmt, names: &mut Names) -> Result<()> {
        let Statement::Function(hidden, args, result, body) = &mut stmt.kind else {
            unreachable!()
        };
        let (_, method) = hidden.split_once('.').unwrap();
        let Some(req) = self.by_name.get(method) else {
            return Ok(());
        };
        let sig = &req.signature;
        let params = &mut args[1..];
        let mut empty = false;
        crate::syntax::visit_returns(body, &mut |expr| {
            empty |= matches!(expr.kind, Expression::Literal(Value::Null))
        });
        // A nullable callback may return null explicitly. Its non-null
        // literals still have to match the scalar in the contract.
        let literal_type = match &sig.result.ty {
            Type::Nullable(inner) if crate::value::closure_interface(class).is_some() => {
                empty = false;
                inner.as_ref()
            }
            ty => ty,
        };
        if params.len() != sig.params.len()
            || Param::required_count(params) != sig.required
            || params
                .iter_mut()
                .zip(&sig.params)
                .any(|(p, (n, t))| p.name != *n || !names.inherit(class, &mut p.ty, t))
            || conflict(&simple_result(result, body), literal_type)
            || !names.inherit(class, result, &sig.result)
            || empty
            || !crate::syntax::returns_on_all_paths(body)
        {
            return Err(stmt.pos.error(format!(
                "interface signature mismatch for method '{method}' in '{}'",
                req.interface
            )));
        }
        Ok(())
    }

    pub(super) fn complete(
        &self,
        class: &str,
        methods: &mut HashMap<String, Rc<Signature>>,
        names: &mut Names,
        generated: &mut Vec<Stmt>,
        forwards: &mut HashMap<String, String>,
    ) -> Result<()> {
        for method in &self.order {
            let req = &self.by_name[method];
            let sig = &req.signature;
            let Some(actual) = methods.get(method) else {
                return Err(req.pos.error(format!(
                    "class '{class}' is missing method '{method}' required by interface '{}'",
                    req.interface
                )));
            };
            if !actual.returns_value
                || actual.required != sig.required
                || actual.params.len() != sig.params.len()
                || actual
                    .params
                    .iter()
                    .zip(&sig.params)
                    .any(|((n, t), (m, u))| n != m || (known(&t.ty) && t != u))
                || (known(&actual.result.ty) && actual.result != sig.result)
                || conflict(&actual.literal, &sig.result.ty)
            {
                return Err(req.pos.error(format!(
                    "interface signature mismatch for method '{method}' in '{}'",
                    req.interface
                )));
            }
            if !known(&actual.result.ty) || actual.params.iter().any(|(_, t)| !known(&t.ty)) {
                // Constrain only this interface implementation, not unrelated
                // callers of the parent or component. The typed bridge replaces
                // a plain forwarding route when a contract needs a boundary.
                generated.push(bridge(
                    class,
                    method,
                    sig,
                    req.pos,
                    names,
                    forwards.remove(method),
                ));
                methods.insert(method.clone(), sig.clone());
            }
        }
        Ok(())
    }
}

fn bridge(
    class: &str,
    method: &str,
    sig: &Signature,
    pos: Pos,
    names: &mut Names,
    component: Option<String>,
) -> Stmt {
    let param = |name: String, ty| Param {
        rest: false,
        name,
        ty,
        pos,
        default: None,
        default_source: None,
        pattern: None,
    };
    let mut params = vec![param("#this".into(), Type::Named(class.into()))];
    for (name, annotation) in &sig.params {
        let mut ty = Type::Dynamic;
        names.inherit(class, &mut ty, annotation);
        params.push(param(name.clone(), ty));
    }
    let mut result = Type::Dynamic;
    names.inherit(class, &mut result, &sig.result);
    let mut args = CallArgs {
        spreads: Vec::new(),
        values: params.iter().map(Param::pattern_source).collect(),
        named: Vec::new(),
    };
    let target = if let Some(field) = component {
        args.values[0].kind = Expression::Property(Box::new(params[0].pattern_source()), field);
        method.to_owned()
    } else {
        format!("#super.{method}")
    };
    let call = Expr {
        pos,
        kind: Expression::MethodCall {
            method: target,
            args: Box::new(args),
        },
    };
    Stmt {
        pos,
        kind: Statement::Function(
            format!("#{class}.{method}"),
            params,
            result,
            vec![Stmt {
                pos,
                kind: Statement::Return(call),
            }],
        ),
    }
}

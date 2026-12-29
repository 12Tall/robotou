//! Automatic composition introduces private instance fields and method routes,
//! not subclass edges or copies of a component's methods.
use super::*;
use crate::syntax::Composition;

// A layout depends on both its parent and the classes it constructs. Use an
// iterative traversal so even a malformed long chain cannot exhaust the stack.
pub(super) fn link_order(module: &Module, order: &[String]) -> Result<Vec<String>> {
    let mut edges = HashMap::new();
    for class in order {
        let parent = module
            .parents
            .get(class)
            .map(|p| (p.name.as_str(), p.pos, false));
        let components = module
            .components
            .get(class)
            .into_iter()
            .flat_map(|c| &c.items)
            .map(|c| (c.name.as_str(), c.pos, true));
        edges.insert(
            class.as_str(),
            parent.into_iter().chain(components).collect::<Vec<_>>(),
        );
    }
    let mut result = Vec::with_capacity(order.len());
    let mut done = HashSet::new();
    let mut visiting = HashMap::new();
    for root in order {
        if done.contains(root.as_str()) {
            continue;
        }
        let mut stack = vec![(root.as_str(), 0usize, false)];
        visiting.insert(root.as_str(), 0);
        while let Some((class, index, _)) = stack.last_mut() {
            let Some(&(next, pos, component)) = edges[*class].get(*index) else {
                result.push((*class).to_owned());
                done.insert(*class);
                visiting.remove(class);
                stack.pop();
                continue;
            };
            *index += 1;
            if done.contains(next) || !edges.contains_key(next) {
                continue;
            }
            if let Some(&start) = visiting.get(next) {
                let kind = if component || stack[start + 1..].iter().any(|edge| edge.2) {
                    "composition"
                } else {
                    "inheritance"
                };
                return Err(pos.error(format!("{kind} cycle involving '{next}'")));
            }
            visiting.insert(next, stack.len());
            stack.push((next, 0, component));
        }
    }
    Ok(result)
}

pub(super) struct Plan<'a> {
    pub declaration: &'a Composition,
    pub depth: usize,
    fields: Vec<(FieldDecl, FieldInit)>,
    routes: Vec<(String, String, Rc<Signature>, Pos)>,
}

impl<'a> Plan<'a> {
    // Resolve constructor names while the list of own parameters is still
    // in source order (before inherited parameters are interleaved).
    pub fn prepare(
        class: &str,
        declaration: &'a Composition,
        ctor: &Stmt,
        classes: &HashMap<String, Rc<Class>>,
        names: &mut Names,
        parent: Option<&Class>,
    ) -> Result<Self> {
        let Statement::Function(_, params, ..) = &ctor.kind else {
            unreachable!()
        };
        let mut plan = Self {
            declaration,
            depth: 1,
            fields: Vec::new(),
            routes: Vec::new(),
        };
        let mut bindings = HashSet::new();
        let mut types = HashMap::new();
        for item in &declaration.items {
            let pos = item.pos;
            let name = &item.name;
            let target = classes
                .get(name)
                .or_else(|| names.session?.classes.get(name))
                .ok_or_else(|| pos.error(format!("'{name}' is not a component class")))?;
            if target.depth >= NESTING_LIMIT {
                return Err(pos.error(format!("composition depth exceeds {NESTING_LIMIT} classes")));
            }
            plan.depth = plan.depth.max(target.depth + 1);
            let origin = names.origin(name);
            if let Some(previous) = types.insert(origin.clone(), item.alias.is_some())
                && (!previous || item.alias.is_none())
            {
                return Err(pos.error(format!(
                    "repeated component '{name}' requires distinct aliases"
                )));
            }
            let binding = item.binding();
            if binding == "this" || !bindings.insert(binding) {
                return Err(pos.error(format!("invalid or duplicate component name '{binding}'")));
            }
            let labels: Vec<_> = target.params.iter().map(|p| p.name.clone()).collect();
            bind_named(
                name,
                &labels,
                Param::required_count(&target.params),
                item.args.values.len(),
                &item.args.named,
                pos,
            )?;
            let mut args = item.args.clone();
            let later = &params[item.preceding..];
            if !later.is_empty() {
                let mut premature = None;
                visit_expressions(args.values.iter_mut().collect(), &mut |n, lexical| {
                    if lexical && later.iter().any(|p| p.name == *n) {
                        premature.get_or_insert_with(|| n.clone());
                    }
                });
                if let Some(n) = premature {
                    return Err(pos.error(format!(
                        "component '{binding}' cannot use later parameter '{n}'"
                    )));
                }
            }
            let shadowed = params
                .iter()
                .chain(parent.into_iter().flat_map(|p| &p.params))
                .any(|p| p.name == *name);
            let ctor = if shadowed {
                names.bind(class, &origin, true)
            } else {
                name.clone()
            };
            let field = item.field(declaration.layer);
            plan.fields.push((
                FieldDecl {
                    name: field.clone(),
                    ty: Type::Named(name.clone()),
                    pos,
                },
                FieldInit {
                    name: field.clone(),
                    pos,
                    value: Expr {
                        pos,
                        kind: Expression::Call(ctor, Box::new(args)),
                    },
                },
            ));
            // Keep diagnostics independent of hash table iteration order.
            let mut methods: Vec<_> = target.methods.iter().collect();
            methods.sort_unstable_by_key(|(name, _)| *name);
            for (method, sig) in methods {
                plan.routes
                    .push((method.clone(), field.clone(), sig.clone(), pos));
            }
        }
        Ok(plan)
    }

    // `start() => engine.start()` is a statement-only method when the
    // selected component method has no result. Preserve the ordinary rules
    // for value-returning methods and for parameters shadowing the alias.
    pub fn normalize_unit_call(&self, stmt: &mut Stmt) {
        let Statement::Function(_, params, Type::Dynamic, body) = &mut stmt.kind else {
            return;
        };
        let [only] = body.as_mut_slice() else { return };
        let Statement::Return(Expr {
            kind: Expression::MethodCall { method, args },
            ..
        }) = &only.kind
        else {
            return;
        };
        let binding = match &args.values[0].kind {
            Expression::Name(name)
                if !params
                    .iter()
                    .flat_map(Param::bound_names)
                    .any(|(n, _)| n == name) =>
            {
                name
            }
            Expression::Property(base, name) if matches!(&base.kind,Expression::Name(n) if n=="this") => {
                name
            }
            _ => return,
        };
        let Some(item) = self
            .declaration
            .items
            .iter()
            .find(|item| item.binding() == binding)
        else {
            return;
        };
        let field = item.field(self.declaration.layer);
        if self
            .routes
            .iter()
            .any(|(n, f, sig, _)| n == method && *f == field && sig.unit)
        {
            let Statement::Return(expr) = std::mem::replace(&mut only.kind, Statement::Break)
            else {
                unreachable!()
            };
            only.kind = Statement::Evaluate(expr);
        }
    }

    pub fn install(
        self,
        fields: &mut Vec<FieldDecl>,
        body: &mut [Stmt],
        methods: &[Stmt],
        signatures: &mut HashMap<String, Rc<Signature>>,
        forwards: &mut HashMap<String, String>,
    ) -> Result<()> {
        let explicit: HashSet<_> = methods
            .iter()
            .filter_map(|s| match &s.kind {
                Statement::Function(n, ..) => n.split_once('.').map(|(_, name)| name),
                _ => None,
            })
            .collect();
        for (method, field, sig, pos) in self.routes {
            if explicit.contains(method.as_str()) {
                continue;
            }
            if signatures.contains_key(&method) || fields.iter().any(|f| f.name == method) {
                return Err(pos.error(format!("component method conflict for '{method}'; define it explicitly on the outer class")));
            }
            forwards.insert(method.clone(), field);
            signatures.insert(method, sig);
        }
        let Statement::Return(Expr {
            kind: Expression::Record(_, inits),
            ..
        }) = &mut body.last_mut().unwrap().kind
        else {
            unreachable!()
        };
        for ((field, init), item) in self.fields.into_iter().zip(&self.declaration.items) {
            let binding = item.binding();
            if fields
                .iter()
                .any(|f| f.name == binding || f.name == field.name)
                || signatures.contains_key(binding)
            {
                return Err(field.pos.error(format!(
                    "component name '{binding}' conflicts with a member"
                )));
            }
            fields.push(field);
            inits.push(init);
        }
        Ok(())
    }
}

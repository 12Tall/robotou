//! Forward must-alias transfer. Unknown means no proof, not disjointness.
use super::*;
use crate::syntax::RecordKind;

impl Body<'_, '_> {
    pub(super) fn step(&mut self, s: &mut State) -> Result<Option<Known>> {
        self.test = None;
        let node = &self.graph.nodes[self.pc];
        let stmt = match node.op {
            Op::Simple(stmt) => stmt,
            Op::Eval(e) | Op::Test(e) => {
                let v = self.value(s, e)?;
                if matches!(node.op, Op::Test(_))
                    && let Some(Known::Bool(b)) = v
                {
                    self.test = Some(b);
                }
                return Ok(None);
            }
            Op::Iter(source, end, _) => {
                let array = self.expr(s, source)?;
                let cursor = node.next[0];
                s.item = None;
                if let Some(e) = end {
                    self.expr(s, e)?;
                } else if matches!(&source.kind,Expression::Array(items) if items.len()<=1) {
                    s.item = s.lookup(array, Part::Index(0));
                } else if matches!(self.graph.nodes[cursor].op, Op::Next) {
                    s.cursors.remove(&cursor);
                    if let Some(a) = array.filter(|a| a.kind == Kind::Array) {
                        s.cursors.insert(cursor, a);
                    }
                }
                return Ok(None);
            }
            Op::Next => {
                // Keep the original source even across rebinding, but consult
                // current contents at every advance, not a literal snapshot.
                s.item = self.select(s, s.cursors.get(&self.pc).copied(), node.pos)?;
                return Ok(None);
            }
            Op::Cleanup => return self.unknown_call(s, node.pos),
            Op::Nop | Op::End => return Ok(None),
        };
        match &stmt.kind {
            Statement::Define(p, _, expr) => {
                let v = self.value(s, expr)?;
                self.bind(s, &p.name, p.pos, v)?;
            }
            Statement::DefinePattern(pattern, _, expr) => {
                let v = self.expr(s, expr)?;
                self.pattern_effects(s, pattern)?;
                for (b, value) in pattern.bindings.iter().zip(s.pattern_values(v, pattern)?) {
                    self.bind(s, &b.name, b.name_pos, value)?;
                }
            }
            Statement::Assign(name, expr) => {
                let v = self.value(s, expr)?;
                self.bind(s, name, stmt.pos, v)?;
            }
            Statement::AssignIndex {
                target,
                index,
                rhs,
                update,
            } => {
                let owner = self.expr(s, target)?;
                let part = self.value(s, index)?.and_then(Known::index);
                self.update(s, owner, part, rhs, update.as_ref().map(|u| u.op), stmt.pos)?;
            }
            Statement::AssignProperty {
                target,
                name,
                access_pos,
                rhs,
                update,
            } => {
                let owner = self.expr(s, target)?;
                self.update(
                    s,
                    owner,
                    Some(Part::Field(name.as_str().into())),
                    rhs,
                    update.map(|(op, _)| op),
                    *access_pos,
                )?;
            }
            Statement::Evaluate(expr) => {
                self.value(s, expr)?;
            }
            Statement::Defer { call, .. } => {
                let Expression::Call(_, args) = &call.kind else {
                    unreachable!()
                };
                for arg in &args.values {
                    self.value(s, arg)?;
                }
            }
            Statement::Return(expr) => {
                let result = self.value(s, expr)?;
                if self.graph.cleanup_returns.contains(&self.pc) {
                    self.unknown_call(s, expr.pos)?;
                }
                if let Some(Known::Ref(root)) = result {
                    if self.scalar_result {
                        return Ok(None);
                    }
                    self.note(
                        expr.pos,
                        format_args!("return forwards value from {}", self.location(root)),
                    )?;
                }
                return Ok(result);
            }
            Statement::Print(args) => {
                for e in args {
                    self.value(s, e)?;
                }
            }
            _ => unreachable!("structured control flow has already been lowered"),
        }
        Ok(None)
    }
    // A missing value can run arbitrary code before a later read.
    // Retain only facts that hold whether or not each fallback ran.
    pub(super) fn pattern_effects(
        &mut self,
        s: &mut State,
        pattern: &crate::syntax::Pattern,
    ) -> Result<()> {
        for default in pattern.defaults() {
            self.analysis.charge(s.cost(), default.pos)?;
            let mut other = s.clone();
            let diagnose = self.diagnose;
            if self.name.is_some() {
                self.diagnose = false;
            }
            self.value(&mut other, default)?;
            self.diagnose = diagnose;
            s.meet(&other);
        }
        Ok(())
    }

    fn select(&mut self, s: &State, array: Fact, pos: Pos) -> Result<Fact> {
        let Some(a) = array.filter(|a| a.kind == Kind::Array) else {
            return Ok(None);
        };
        let Some(&len) = s.lengths.get(&a.id) else {
            return Ok(None);
        };
        self.analysis.charge(len.min(s.fields.len()) + 1, pos)?;
        if let Some(o) = s.uniform(array) {
            return Ok(Some(o));
        }
        if !(2..=16).contains(&len) {
            return Ok(None);
        }
        // Only complete lists of concrete candidates can prove membership.
        let mut ids = vec![];
        for i in 0..len {
            let Some(o) = s.lookup(array, Part::Index(i)) else {
                return Ok(None);
            };
            if !matches!(o.id, Id::Allocation(_)) {
                return Ok(None);
            }
            if !ids.contains(&o.id) {
                ids.push(o.id);
            }
        }
        self.analysis.charge(32 + ids.len(), pos)?;
        let id = Id::Selection(self.analysis.selections.len());
        self.analysis.selections.push(ids);
        Ok(Some(Origin {
            id,
            module: self.module,
            pos,
            kind: Kind::Parameter,
        }))
    }
    pub(super) fn location(&self, o: Origin) -> String {
        if o.module == self.module {
            o.pos.to_string()
        } else {
            format!("{}:{}", self.program.modules[o.module].source, o.pos)
        }
    }
    fn bind(&mut self, s: &mut State, name: &str, pos: Pos, value: Option<Known>) -> Result<()> {
        let (bindings, slot) = if let Some(id) = self.global(name) {
            self.dirty = true;
            if self.summarize {
                self.log_global(id, value, pos);
            }
            if self.name.is_some()
                && let Some(Known::Ref(v)) = value
            {
                self.note(
                    pos,
                    format_args!(
                        "value from {} stored in module binding '{name}'",
                        self.location(v)
                    ),
                )?;
            }
            (&mut s.globals, id)
        } else if let Some(slot) = self.graph.slot(self.pc, name) {
            (&mut s.vars, slot)
        } else {
            self.dirty = true;
            if self.summarize {
                self.unavailable("writes an unresolved binding");
            }
            return Ok(());
        };
        if let Some(v) = value {
            bindings.insert(slot, v);
        } else {
            bindings.remove(&slot);
        }
        if let Some(Known::Ref(v)) = value
            && !name.starts_with('#')
            && self.analysis.explain
        {
            let what = match v.id {
                Id::Arg(_) => "parameter",
                Id::Allocation(_) => "container",
                Id::Selection(_) => "array selection",
            };
            self.note(
                pos,
                format_args!("'{name}' refers to {what} at {}", self.location(v)),
            )?;
        }
        Ok(())
    }
    pub(super) fn unknown_call(&mut self, s: &mut State, pos: Pos) -> Result<Option<Known>> {
        self.dirty = true;
        if self.summarize {
            self.log_forget(pos);
        }
        s.clear_heap();
        s.globals.retain(|id, _| !self.program.mutable.contains(id));
        self.note(
            pos,
            format_args!("unresolved call effects; runtime checks retained"),
        )?;
        Ok(None)
    }
    fn conflict(
        &mut self,
        s: &State,
        owner: Origin,
        value: Option<Known>,
        pos: Pos,
        operation: &str,
    ) -> Result<()> {
        if self.record
            && self.diagnose
            && let Some(Known::Ref(rhs)) = value
        {
            self.analysis.charge(s.fields.len() + 1, pos)?;
            let candidates = match owner.id {
                Id::Selection(i) => self.analysis.selections[i].as_slice(),
                _ => &[],
            };
            if s.reaches(rhs, owner, candidates) {
                let reason = if rhs.id == owner.id {
                    format!(
                        "a container cannot contain itself (target at {})",
                        self.location(owner)
                    )
                } else {
                    format!(
                        "target at {}, stored value at {} already contains that target",
                        self.location(owner),
                        self.location(rhs)
                    )
                };
                return Err(pos.error(format!(
                    "safety: {operation} would create a cycle if reached; {reason}"
                )));
            }
        }
        Ok(())
    }
    fn update(
        &mut self,
        s: &mut State,
        owner: Fact,
        part: Option<Part>,
        rhs: &Expr,
        op: Option<&str>,
        pos: Pos,
    ) -> Result<()> {
        if matches!(op, Some("??" | "&&" | "||")) {
            // A conditional write cannot establish a must-alias fact.
            self.analysis.charge(s.cost(), pos)?;
            let mut taken = s.clone();
            self.value(&mut taken, rhs)?;
            self.store(&mut taken, owner, part, None, pos)?;
            s.meet(&taken);
            return Ok(());
        }
        let v = self.value(s, rhs)?;
        self.store(s, owner, part, v.filter(|_| op.is_none()), pos)
    }

    fn store(
        &mut self,
        s: &mut State,
        owner: Fact,
        part: Option<Part>,
        value: Option<Known>,
        pos: Pos,
    ) -> Result<()> {
        self.dirty = true;
        let Some(to) = owner else {
            if self.summarize {
                self.log_forget(pos);
            }
            s.clear_heap();
            return self.note(
                pos,
                format_args!("unknown write target; runtime checks retained"),
            );
        };
        let action = if matches!(part, Some(Part::Field(_))) {
            "property assignment"
        } else {
            "array assignment"
        };
        self.conflict(s, to, value, pos, action)?;
        match to.id {
            Id::Arg(_)
                if self.summarize
                    && self.log(
                        to,
                        |i| summary::Effect::Store(i, part.clone(), value, action),
                        pos,
                    ) => {}
            Id::Arg(_) => {
                // Different parameters do not imply disjoint storage.
                s.clear_heap();
                if let Some(Known::Ref(v)) = value {
                    self.note(
                        pos,
                        format_args!(
                            "value from {} stored through parameter at {}",
                            self.location(v),
                            to.pos
                        ),
                    )?;
                }
            }
            Id::Selection(i) => {
                if self.summarize {
                    self.log_forget(pos);
                }
                // Forget a possibly overwritten edge on every candidate,
                // without asserting that they were all actually written.
                self.analysis.charge(s.fields.len(), pos)?;
                let choices = &self.analysis.selections[i];
                s.fields.retain(|(id, key), _| {
                    !choices.contains(id) || part.as_ref().is_some_and(|p| p != key)
                });
                return Ok(());
            }
            Id::Allocation(_) => {}
        }
        if let Some(key) = part {
            s.set(to.id, key, value);
        } else {
            s.fields.retain(|(id, _), _| *id != to.id);
            self.note(pos, format_args!("dynamic index; runtime checks retained"))?;
        }
        Ok(())
    }
    pub(super) fn push(
        &mut self,
        s: &mut State,
        owner: Fact,
        value: Option<Known>,
        pos: Pos,
    ) -> Result<Option<Known>> {
        let Some(to) = owner.filter(|o| o.kind == Kind::Array) else {
            return self.unknown_call(s, pos);
        };
        self.dirty = true;
        self.conflict(s, to, value, pos, "array push")?;
        if self.summarize {
            self.log(to, |i| summary::Effect::Push(i, value), pos);
        }
        if let Some(&n) = s.lengths.get(&to.id) {
            s.set(to.id, Part::Index(n), value);
            s.lengths.insert(to.id, n + 1);
        }
        Ok(None)
    }
    fn fresh(&mut self, e: &Expr, kind: Kind) -> Origin {
        self.analysis.allocations += 1;
        Origin {
            id: Id::Allocation(self.analysis.allocations),
            module: self.module,
            pos: e.pos,
            kind,
        }
    }
    fn expr(&mut self, s: &mut State, e: &Expr) -> Result<Fact> {
        Ok(self.value(s, e)?.and_then(Known::reference))
    }
    pub(super) fn value(&mut self, s: &mut State, e: &Expr) -> Result<Option<Known>> {
        self.analysis.charge(1, e.pos)?;
        self.analysis.nesting += 1;
        let result = self.evaluate(s, e);
        self.analysis.nesting -= 1;
        result
    }
    fn evaluate(&mut self, s: &mut State, e: &Expr) -> Result<Option<Known>> {
        use Expression::*;
        match &e.kind {
            Literal(Value::Bool(b)) => return Ok(Some(Known::Bool(*b))),
            Literal(Value::Int(n)) => return Ok(usize::try_from(*n).ok().map(Known::Index)),
            Literal(_) => {}
            Name(name) => {
                if self.analysis.explain
                    && self.record
                    && !self.expanded
                    && let Some(slot) = self.graph.slot(self.pc, name)
                {
                    self.reads.insert(slot);
                }
                return Ok(self.read(s, name));
            }
            Unary(op, v) => {
                if let Some(Known::Bool(b)) = self.value(s, v)?
                    && *op == "!"
                {
                    return Ok(Some(Known::Bool(!b)));
                }
            }
            Template(parts) => {
                for p in parts {
                    self.value(s, p)?;
                }
            }
            Arithmetic(op, args) => {
                let (a, b) = e.kind.operands();
                let left = self.value(s, a)?;
                let right = self.value(s, b)?;
                let name = crate::syntax::infix_method(op).unwrap();
                if self.program.routes.operators.contains(name)
                    && matches!(left, None | Some(Known::Ref(_)))
                {
                    let result = self.call(s, e, name, args, vec![left, right])?;
                    // Ordering observes the sign, never the method's raw value.
                    return Ok(if name == "compareTo" { None } else { result });
                }
            }
            Binary(op, a, b) => {
                let left = self.value(s, a)?;
                let right = self.value(s, b)?;
                if *op == "#loan_add"
                    && let (Some(Known::Index(start)), Some(Known::Index(i))) = (left, right)
                {
                    return Ok(start.checked_add(i).map(Known::Index));
                }
                if matches!(*op, "==" | "!=") {
                    let equal = match (&a.kind, &b.kind, left, right) {
                        (Literal(a), Literal(b), _, _) => Some(a.strict_eq(b)),
                        (_, _, Some(Known::Bool(x)), Some(Known::Bool(y))) => Some(x == y),
                        (_, _, Some(Known::Ref(x)), Some(Known::Ref(y)))
                            if x.id == y.id
                                && (!matches!(x.id, Id::Arg(_)) || x.kind == Kind::Array) =>
                        {
                            Some(true)
                        }
                        (_, _, Some(Known::Ref(x)), Some(Known::Ref(y)))
                            if matches!((x.id, y.id), (Id::Allocation(_), Id::Allocation(_))) =>
                        {
                            Some(x.id == y.id)
                        }
                        _ => None,
                    };
                    return Ok(equal.map(|eq| Known::Bool(eq == (*op == "=="))));
                }
            }
            ShortCircuit(op, left, right) => {
                let value = self.value(s, left)?;
                if let Some(Known::Bool(flag)) = value
                    && matches!(*op, "&&" | "||")
                {
                    if flag == (*op == "||") {
                        return Ok(value);
                    }
                    return self.value(s, right);
                }
                self.analysis.charge(s.cost(), e.pos)?;
                let mut taken = s.clone();
                self.value(&mut taken, right)?;
                s.meet(&taken);
            }
            Choose(test, a, b) => {
                if let Some(Known::Bool(t)) = self.value(s, test)? {
                    return self.value(s, if t { a } else { b });
                }
                self.analysis.charge(s.cost(), e.pos)?;
                let mut other = s.clone();
                let diagnose = self.diagnose;
                if self.name.is_some() {
                    self.diagnose = false;
                }
                let yes = self.value(s, a)?;
                let no = self.value(&mut other, b)?;
                self.diagnose = diagnose;
                s.meet(&other);
                if yes == no {
                    return Ok(yes);
                }
            }
            Spread(kind, operands) => {
                // The outer container is new. Neither offsets nor the last
                // writer of a field are known across a dynamic spread.
                for operand in operands {
                    self.value(s, operand)?;
                }
                let kind = match kind {
                    crate::syntax::SpreadKind::Array(_) => Kind::Array,
                    crate::syntax::SpreadKind::Object(_) => Kind::Record,
                };
                return Ok(Some(Known::Ref(self.fresh(e, kind))));
            }
            Array(items) => {
                let root = self.fresh(e, Kind::Array);
                let values = items
                    .iter()
                    .map(|item| self.value(s, item))
                    .collect::<Result<Vec<_>>>()?;
                s.lengths.insert(root.id, items.len());
                for (i, v) in values.into_iter().enumerate() {
                    s.set(root.id, Part::Index(i), v);
                }
                return Ok(Some(Known::Ref(root)));
            }
            Record(kind, fields) => {
                let kind = match kind {
                    RecordKind::Named(n) => self
                        .program
                        .routes
                        .class(self.module, n)
                        .map_or(Kind::Record, Kind::Class),
                    _ => Kind::Record,
                };
                let root = self.fresh(e, kind);
                let mut values = vec![];
                for f in fields {
                    values.push(self.value(s, &f.value)?);
                }
                for (f, v) in fields.iter().zip(values) {
                    s.set(root.id, Part::Field(f.name.as_str().into()), v);
                }
                return Ok(Some(Known::Ref(root)));
            }
            Property(target, name) => {
                let base = self.expr(s, target)?;
                return Ok(s.get(base, Part::Field(name.as_str().into())));
            }
            Index(target, index) => {
                let base = self.expr(s, target)?;
                if let Some(key) = self.value(s, index)?.and_then(Known::index) {
                    return Ok(s.get(base, key));
                }
                return Ok(self.select(s, base, e.pos)?.map(Known::Ref));
            }
            Call(name, args) | MethodCall { method: name, args } => {
                let values = args
                    .values
                    .iter()
                    .map(|arg| self.value(s, arg))
                    .collect::<Result<Vec<_>>>()?;
                return self.call(s, e, name, args, values);
            }
        }
        Ok(None)
    }
}

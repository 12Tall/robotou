use super::{field::Access, *};

enum Region<'a> {
    Resize,
    Point(&'a Expr),
    Borrow(&'a Loan),
}

impl Visit<'_, '_, '_> {
    pub(super) fn slot(&self, n: &str) -> Option<usize> {
        self.plan.graph.slot(self.pc, n)
    }
    fn has_array(&self) -> bool {
        self.active.iter().any(|l| l.index.is_some())
    }
    fn call_conflict(&self) -> Option<&Loan> {
        self.active
            .iter()
            .copied()
            .find(|l| l.index.is_some() || l.field.is_some() || l.owner < self.plan.module_slots)
    }
    pub(super) fn barrier(&self, pos: Pos) -> Result<()> {
        if let Some(l) = self.call_conflict() {
            return Err(pos.error(format!(
                "cannot prove call effects while '{}' is borrowed at {}",
                l.name, l.pos
            )));
        }
        Ok(())
    }
    pub(super) fn binding_access(&self, n: &str, pos: Pos, write: bool) -> Result<()> {
        let slot = self.slot(n);
        if slot.is_some_and(|slot| self.plan.loans.contains_key(&slot)) {
            return Err(pos.error(format!(
                "scoped borrow '{n}' cannot be rebound, copied or escape; use raw {n}[0]"
            )));
        }
        for l in &self.active {
            if Some(l.owner) != slot {
                continue;
            }
            if l.field.is_some() {
                if write {
                    return Err(pos.error(l.message("object rebind")));
                }
            } else if write || l.write {
                return Err(pos.error(l.message(if write { "write" } else { "read" })));
            }
        }
        Ok(())
    }
    pub(super) fn ordinary(&mut self, n: &str, pos: Pos, write: bool) -> Result<()> {
        self.binding_access(n, pos, write)?;
        let slot = self.slot(n);
        // A whole aggregate could expose a nested alias (including via
        // formatting). Only scalar values or checked element reads are safe
        // to observe in the presence of an exclusive element loan.
        if !write && self.active.iter().any(|l| l.index.is_some() && l.write) {
            match slot
                .and_then(|i| self.plan.bindings.get(&i))
                .map(|b| b.storage)
            {
                Some(Storage::Scalar) => (),
                Some(Storage::Array) => {
                    return Err(pos.error(
                        "cannot prove aggregate read is disjoint from an exclusive element borrow",
                    ));
                }
                // Includes inferred loop counters: validate the actual value
                // before any traversal, not merely its original initializer.
                _ => self.scalars.push(pos),
            }
        } else if !write && self.exclusive_field() {
            let binding = slot.and_then(|s| self.plan.bindings.get(&s));
            match binding {
                // An i32 array cannot contain the borrowed record.
                Some(b) if matches!(b.storage, Storage::Scalar | Storage::Array) => (),
                Some(b) if b.record.layout.is_some() => {
                    return Err(pos.error(
                        "cannot read a whole object while a field is exclusively borrowed",
                    ));
                }
                _ => self.scalars.push(pos),
            }
        }
        Ok(())
    }
    // The erased reference and each dynamic comparison reload the original
    // binding. Unrelated inner scopes may shadow it when no reload is needed.
    pub(super) fn visible(&self, l: &Loan, pos: Pos) -> Result<()> {
        if self.slot(&l.name) != Some(l.owner) {
            return Err(pos.error(format!(
                "cannot shadow '{}' when accessing its borrow at {}",
                l.name, l.pos
            )));
        }
        Ok(())
    }
    fn deref(&mut self, n: &str, pos: Pos, index: &Expr) -> Result<()> {
        let Some(l) = self.slot(n).and_then(|s| self.plan.loans.get(&s)) else {
            return Err(pos.error("raw access requires a scoped borrow"));
        };
        if l.span.is_some() {
            self.subscript(index)?;
        } else if constant(index) != Some(0) {
            return Err(index
                .pos
                .error("a scoped borrow only permits raw access at [0]"));
        }
        self.visible(l, pos)?;
        if !earlier(l.pos, pos) {
            return Err(pos.error("borrow is not available at this access"));
        }
        self.accesses.push((
            pos,
            AccessSite {
                loan: l.clone(),
                in_bounds: l.span.is_some() && self.plan.in_bounds(self.pc, l, index),
            },
        ));
        Ok(())
    }
    fn array(&self, e: &Expr) -> Result<usize> {
        if let E::Name(n) = &e.kind
            && let Some(slot) = self.slot(n)
            && self
                .plan
                .bindings
                .get(&slot)
                .is_some_and(|b| b.storage == Storage::Array)
        {
            Ok(slot)
        } else {
            Err(e.pos.error(
                "while an element is borrowed, access arrays through an i32[] or [i32; N] binding",
            ))
        }
    }
    // Only at a boundary after ALL reads in this node: assignment commits
    // after its RHS, and a new element loan starts after index evaluation.
    fn finish_reads(&mut self) {
        self.active
            .retain(|l| !self.plan.graph.last(self.pc, l.slot));
    }
    fn compare(
        &mut self,
        slot: usize,
        operand: Pos,
        region: Region<'_>,
        write: bool,
        pos: Pos,
    ) -> Result<()> {
        let (interval, new_start) = match region {
            Region::Resize => (None, None),
            // An ordinary index guard also enforces the operand type. Keep
            // that guard unless the point is known to be an i32.
            Region::Point(e) => (self.plan.known_point(self.pc, e), None),
            Region::Borrow(l) => (Some(l.interval), l.span.as_ref().and(l.index.as_ref())),
        };
        let resize = matches!(region, Region::Resize);
        let root = self.plan.bindings[&slot].root;
        let (n, _) = self.plan.graph.slots[slot];
        for l in &self.active {
            let Some(saved) = &l.index else {
                if l.owner == slot && l.write {
                    return Err(pos.error(l.message("array read")));
                }
                continue;
            };
            if !write && !l.write {
                continue;
            }
            let other = self.plan.bindings[&l.owner].root;
            let same = root == other;
            if !same
                && self.plan.fresh_arrays.contains(&root)
                && self.plan.fresh_arrays.contains(&other)
            {
                continue;
            }
            let op = if resize {
                "array resize"
            } else if write {
                "element write"
            } else {
                "element read"
            };
            let msg = l.message(op);
            if resize && same {
                return Err(pos.error(msg));
            }
            if let Some(other) = interval {
                if l.interval.disjoint(other) {
                    continue;
                }
                // Only literal overlaps are static errors. Symbolic bounds
                // may still fail admission before any overlap is observed.
                if same && l.interval.fixed().is_some() && other.fixed().is_some() {
                    return Err(pos.error(msg));
                }
            }
            self.visible(l, pos)?;
            self.remaining = self.remaining.checked_sub(128).ok_or_else(|| limit(pos))?;
            self.guards.push((
                operand,
                Guard {
                    pos,
                    first: l.name.clone(),
                    kind: if resize {
                        GuardKind::Resize
                    } else {
                        GuardKind::Element {
                            saved: saved.clone(),
                            old_end: l.span.as_ref().map(|s| s.end.clone()),
                            other: n.into(),
                            new_start: new_start.cloned(),
                        }
                    },
                    message: msg,
                },
            ));
        }
        Ok(())
    }
    fn subscript(&mut self, index: &Expr) -> Result<()> {
        // Merely consulting a binding as an index cannot traverse an
        // aggregate. Both backends still validate the actual index type.
        if let E::Name(n) = &index.kind {
            self.binding_access(n, index.pos, false)
        } else {
            self.expr(index)
        }
    }
    fn access(&mut self, base: &Expr, index: &Expr, write: bool, pos: Pos) -> Result<()> {
        if let Some((n, at)) = raw(base) {
            return self.deref(n, at, index);
        }
        if !self.has_array() {
            self.expr(base)?;
            return self.expr(index);
        }
        let slot = self.array(base)?;
        self.subscript(index)?;
        self.compare(slot, index.pos, Region::Point(index), write, pos)
    }
    pub(super) fn expr(&mut self, e: &Expr) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(self.active.len() + 1)
            .ok_or_else(|| limit(e.pos))?;
        match &e.kind {
            E::Literal(_) => {}
            E::Name(n) => self.ordinary(n, e.pos, false)?,
            E::Unary("&", _) => {
                return Err(e
                    .pos
                    .error("an address must initialize a scoped borrow; it cannot escape"));
            }
            E::Unary("#raw", _) => {
                return Err(e.pos.error("invalid scoped borrow expression"));
            }
            E::Unary(_, v) => self.expr(v)?,
            E::Property(base, n) => {
                if n == "length"
                    && let E::Name(binding) = &base.kind
                    && let Some(l) = self.slot(binding).and_then(|s| self.plan.loans.get(&s))
                    && l.span.is_some()
                {
                    if !earlier(l.pos, e.pos) {
                        return Err(e.pos.error("borrow is not available at this access"));
                    }
                    self.accesses.push((
                        e.pos,
                        AccessSite {
                            loan: l.clone(),
                            in_bounds: false,
                        },
                    ));
                    return Ok(());
                }
                if self.has_array() && n == "length" && self.array(base).is_ok() {
                    return Ok(());
                }
                if self.has_field() {
                    self.property(base, n, e.pos, Access::Read)?;
                } else {
                    self.expr(base)?;
                }
            }
            E::Index(base, index) => self.access(base, index, false, e.pos)?,
            E::Arithmetic(_, _) | E::Binary(..) => {
                // Where calls are forbidden, preserve scalar arithmetic but
                // do not permit a dynamic left operand to enter user code.
                if matches!(e.kind, E::Arithmetic(..)) && self.call_conflict().is_some() {
                    self.builtin_only.push(e.pos);
                }
                let (a, b) = e.kind.operands();
                self.expr(a)?;
                self.expr(b)?;
            }
            E::ShortCircuit(_, left, right) => {
                self.expr(left)?;
                self.expr(right)?;
            }
            E::Choose(test, a, b) => {
                self.expr(test)?;
                self.expr(a)?;
                self.expr(b)?;
            }
            E::Template(args) | E::Spread(_, args) | E::Array(args) => {
                for arg in args {
                    self.expr(arg)?;
                }
            }
            E::Record(_, fields) => {
                for f in fields {
                    self.expr(&f.value)?;
                }
            }
            E::MethodCall { method, args }
                if self.has_array()
                    && !self.has_field()
                    && matches!(method.as_str(), "push" | "pop") =>
            {
                let slot = self.array(&args.values[0])?;
                self.compare(slot, args.values[0].pos, Region::Resize, true, e.pos)?;
                for a in &args.values[1..] {
                    self.expr(a)?;
                }
            }
            E::Call(_, args) | E::MethodCall { args, .. } => {
                if let E::Call(n, _) = &e.kind
                    && self
                        .slot(n)
                        .is_some_and(|s| self.plan.loans.contains_key(&s))
                {
                    return Err(e.pos.error("a scoped borrow is not callable"));
                }
                // Only closed scalar formulas can have this internal suffix.
                if !matches!(&e.kind, E::Call(n, _) if n.ends_with("#borrow")) {
                    self.barrier(e.pos)?;
                }
                for a in &args.values {
                    self.expr(a)?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn statement(&mut self, stmt: &Stmt) -> Result<bool> {
        match &stmt.kind {
            S::Define(
                p,
                _,
                Expr {
                    pos,
                    kind: E::Unary("&", target),
                },
            ) => {
                let l = &self.plan.loans[&self.slot(&p.name).unwrap()];
                if l.index.is_some() {
                    let E::Index(_, i) = &target.kind else {
                        unreachable!()
                    };
                    let mut check = |bound: &Expr| -> Result<()> {
                        let operand = if let E::Unary("#loan_i32", v) = &bound.kind {
                            v
                        } else {
                            bound
                        };
                        if l.owner < self.plan.module_slots
                            && self.plan.bindings[&l.owner].mutable
                            && !matches!(operand.kind, E::Name(_) | E::Literal(_))
                        {
                            return Err(bound.pos.error(
                                "capture the index separately before borrowing a mutable module array",
                            ));
                        }
                        self.subscript(bound)
                    };
                    if let E::Binary("#range", lo, hi) = &i.kind {
                        check(lo)?;
                        check(hi)?;
                    } else {
                        check(i)?;
                    }
                    if self
                        .accesses
                        .iter()
                        .any(|(_, access)| access.loan.slot == l.slot)
                    {
                        return Err(i.pos.error("cannot use a borrow in its own initializer"));
                    }
                    self.finish_reads();
                    self.compare(l.owner, *pos, Region::Borrow(l), l.write, *pos)?;
                } else if let Some(field) = &l.field {
                    // The receiver is simple, but use the `&` position for the
                    // check so the declaration's erased operand can be wrapped.
                    let base = name(&l.name, *pos);
                    self.property(&base, field, *pos, Access::Borrow { write: l.write })?;
                } else {
                    for old in &self.active {
                        if l.owner == old.owner && (l.write || old.write) {
                            return Err(pos.error(old.message(if l.write {
                                "write borrow"
                            } else {
                                "read borrow"
                            })));
                        }
                    }
                }
                return Ok(true);
            }
            S::Define(
                p,
                _,
                Expr {
                    pos,
                    kind: E::Name(n),
                },
            ) if self.has_field()
                && !self.active.iter().any(|l| l.index.is_some() && l.write)
                && (p.ty == Type::Dynamic
                    || self.plan.bindings[&self.slot(&p.name).unwrap()]
                        .record
                        .layout
                        .is_some()) =>
            {
                // Copying an ordinary alias neither observes nor mutates a
                // field; later uses of the alias still undergo loan checks.
                self.binding_access(n, *pos, false)?;
            }
            S::DefinePattern(pattern, _, v) => {
                self.expr(v)?;
                for default in pattern.defaults() {
                    self.expr(default)?;
                }
            }
            S::Define(_, _, v) | S::Evaluate(v) | S::Return(v) => self.expr(v)?,
            S::Assign(n, rhs) => {
                self.expr(rhs)?;
                self.finish_reads();
                self.ordinary(n, stmt.pos, true)?;
            }
            S::AssignIndex {
                target,
                index,
                rhs,
                update: None,
            } if self.has_array() && raw(target).is_none() => {
                let slot = self.array(target)?;
                self.subscript(index)?;
                self.expr(rhs)?;
                self.finish_reads();
                self.compare(slot, index.pos, Region::Point(index), true, stmt.pos)?;
            }
            S::AssignIndex {
                target, index, rhs, ..
            } => {
                self.access(target, index, true, stmt.pos)?;
                self.expr(rhs)?;
            }
            S::AssignProperty {
                target,
                name,
                access_pos,
                rhs,
                update,
            } if self.has_field() => {
                self.property(
                    target,
                    name,
                    *access_pos,
                    Access::Write {
                        update: update.is_some(),
                    },
                )?;
                self.expr(rhs)?;
            }
            S::AssignProperty { target, rhs, .. } => {
                self.expr(target)?;
                self.expr(rhs)?;
            }
            S::Defer { call, .. } => {
                let E::Call(n, args) = &call.kind else {
                    unreachable!()
                };
                if self
                    .slot(n)
                    .is_some_and(|s| self.plan.loans.contains_key(&s))
                {
                    return Err(call.pos.error("a scoped borrow is not callable"));
                }
                // Only argument evaluation happens now. Capturing a bare
                // reference does not traverse the aggregate. Function effects
                // are checked on normal exit edges; errors never resume here.
                for arg in &args.values {
                    if n != "#print"
                        && let E::Name(binding) = &arg.kind
                    {
                        // An element loan does not borrow the array slot.
                        // The eventual call, not copying its handle, may
                        // inspect elements or resize the array.
                        if self.array(arg).is_err() {
                            self.binding_access(binding, arg.pos, false)?;
                        }
                    } else {
                        self.expr(arg)?;
                    }
                }
            }
            S::Print(args) => {
                for a in args {
                    self.expr(a)?;
                }
            }
            _ => unreachable!(),
        }
        Ok(false)
    }
}

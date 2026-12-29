//! Erase each verified capability. A comparison wraps the actual index or
//! receiver and returns it unchanged. This preserves lazy arms, operand order,
//! and single evaluation even for expressions inside loop headers.
use super::*;

pub(super) fn apply(body: &mut Vec<Stmt>, mut edits: Edits) -> Result<()> {
    edits.list(body)?;
    if let Some(pos) = edits
        .guards
        .keys()
        .chain(&edits.scalars)
        .chain(&edits.builtin_only)
        .min_by_key(|p| (p.line, p.col))
    {
        return Err(pos.error("unresolved borrow check"));
    }
    Ok(())
}
fn take_expr(e: &mut Expr) -> Expr {
    std::mem::replace(
        e,
        Expr {
            pos: e.pos,
            kind: E::Literal(Value::Null),
        },
    )
}

impl Edits {
    fn list(&mut self, body: &mut Vec<Stmt>) -> Result<()> {
        // A range needs two scalar locals in this exact lexical scope.
        // Don't create a slice object, copy elements or re-evaluate a bound.
        let range = |s: &Stmt| {
            matches!(&s.kind, S::Define(_, _, Expr { kind: E::Unary("&", place), .. })
            if matches!(&place.kind, E::Index(_, i) if matches!(i.kind, E::Binary("#range", ..))))
        };
        if !body.iter().any(range) {
            for s in body {
                self.stmt(s)?;
            }
            return Ok(());
        }
        let original = std::mem::take(body);
        body.reserve(original.len());
        for mut s in original {
            if range(&s) {
                self.span(s, body)?;
            } else {
                self.stmt(&mut s)?;
                body.push(s);
            }
        }
        Ok(())
    }
    fn span(&mut self, stmt: Stmt, body: &mut Vec<Stmt>) -> Result<()> {
        let S::Define(mut param, _, init) = stmt.kind else {
            unreachable!()
        };
        let at = init.pos;
        let loan = self
            .declarations
            .remove(&at)
            .ok_or_else(|| at.error("unresolved scoped borrow"))?;
        let E::Unary(_, place) = init.kind else {
            unreachable!()
        };
        let E::Index(array, index) = place.kind else {
            unreachable!()
        };
        let E::Binary("#range", mut lo, mut hi) = index.kind else {
            unreachable!()
        };
        self.expr(&mut lo)?;
        self.expr(&mut hi)?;
        // A projected range is still a call: both actual arguments must
        // run before the first explicit parameter conversion can fail.
        if matches!(lo.kind, E::Unary("#loan_i32", _)) && !matches!(hi.kind, E::Literal(_)) {
            for (side, bound) in [("lo", &mut *lo), ("hi", &mut *hi)] {
                let value = match &mut bound.kind {
                    E::Unary("#loan_i32", arg) => &mut **arg,
                    _ => bound,
                };
                param.name = format!("#loan:{side}:{}", loan.slot);
                let init = std::mem::replace(value, name(&param.name, at));
                body.push(Stmt {
                    pos: stmt.pos,
                    kind: S::Define(param.clone(), false, init),
                });
            }
        }
        param.name = loan.index.unwrap();
        let start = name(&param.name, at);
        // Leave the first binding inferred. The range intrinsic checks the
        // exact i32 types (no implicit numeric conversion) and both bounds.
        body.push(Stmt {
            pos: stmt.pos,
            kind: S::Define(param.clone(), false, *lo),
        });
        param.name = loan.span.unwrap().end;
        param.ty = Type::I32;
        let mut end = if loan.proven_admission {
            *hi
        } else {
            intrinsic("#loan_range", vec![*array, start, *hi], at)
        };
        self.guard(at, &mut end);
        body.push(Stmt {
            pos: stmt.pos,
            kind: S::Define(param, false, end),
        });
        Ok(())
    }
    fn guard(&mut self, at: Pos, e: &mut Expr) {
        let Some(guards) = self.guards.remove(&at) else {
            return;
        };
        for Guard {
            pos,
            first,
            kind,
            message,
        } in guards
        {
            let value = take_expr(e);
            let message = Expr {
                pos,
                kind: E::Literal(Value::Text(message.into())),
            };
            let first = name(&first, pos);
            *e = match kind {
                GuardKind::Element {
                    saved,
                    old_end,
                    other,
                    new_start,
                } => {
                    let function = match (old_end.is_some(), new_start.is_some()) {
                        (false, false) => "#loan_guard",
                        (true, false) => "#loan_range_point",
                        (false, true) => "#loan_point_range",
                        (true, true) => "#loan_ranges",
                    };
                    let mut args = vec![first, name(&saved, pos)];
                    if let Some(end) = old_end {
                        args.push(name(&end, pos));
                    }
                    args.push(name(&other, pos));
                    if let Some(start) = new_start {
                        args.push(name(&start, pos));
                    }
                    args.extend([value, message]);
                    intrinsic(function, args, pos)
                }
                GuardKind::Resize => intrinsic("#loan_move", vec![first, value, message], pos),
                GuardKind::Field => {
                    intrinsic("#loan_field_guard", vec![first, value, message], pos)
                }
            };
        }
    }
    fn stmt(&mut self, stmt: &mut Stmt) -> Result<()> {
        match &mut stmt.kind {
            S::Define(p, mutable, e) if matches!(e.kind, E::Unary("&", _)) => {
                let Some(loan) = self.declarations.remove(&e.pos) else {
                    return Err(e.pos.error("unresolved scoped borrow"));
                };
                if let Some(saved) = &loan.index {
                    let E::Unary(_, base) = &mut e.kind else {
                        unreachable!()
                    };
                    let E::Index(array, index) = &mut base.kind else {
                        unreachable!()
                    };
                    self.expr(index)?;
                    p.name = saved.clone();
                    p.ty = Type::I32;
                    *mutable = false;
                    let at = e.pos;
                    *e = if loan.proven_admission {
                        // Static fixed layout + valid literal. Keep normal
                        // element checks and any required alias comparison.
                        (**index).clone()
                    } else {
                        intrinsic(
                            "#loan_index",
                            vec![(**array).clone(), (**index).clone()],
                            at,
                        )
                    };
                    self.guard(at, e);
                } else if loan.field.is_some() {
                    let mut place = loan.reference(e.pos, None, false);
                    let E::Property(receiver, _) = &mut place.kind else {
                        unreachable!()
                    };
                    self.guard(e.pos, receiver);
                    stmt.kind = S::Evaluate(place);
                } else {
                    // A direct slot has no runtime pointer, hidden copy or
                    // cleanup obligation. Keep the ordinary initialization check.
                    stmt.kind = S::Evaluate(loan.scalar(name(&loan.name, e.pos)));
                }
            }
            S::DefinePattern(pattern, _, e) => {
                self.expr(e)?;
                for default in pattern.defaults_mut() {
                    self.expr(default)?;
                }
            }
            S::Define(_, _, e)
            | S::Assign(_, e)
            | S::Evaluate(e)
            | S::Defer { call: e, .. }
            | S::Return(e)
            | S::Throw(e) => self.expr(e)?,
            S::AssignIndex {
                target,
                index,
                rhs,
                update,
            } => {
                self.expr(rhs)?;
                if let Some((_, at)) = raw(target) {
                    self.expr(index)?;
                    let site = self
                        .accesses
                        .get(&at)
                        .ok_or_else(|| at.error("unresolved scoped borrow"))?;
                    let l = &site.loan;
                    let place = name(&l.name, at);
                    if l.index.is_some() {
                        **target = place;
                        **index = l.subscript(take_expr(index), at, site.in_bounds);
                    } else if let Some(field) = &l.field {
                        let value = std::mem::replace(
                            rhs,
                            Expr {
                                pos: at,
                                kind: E::Literal(Value::Null),
                            },
                        );
                        stmt.kind = S::AssignProperty {
                            target: Box::new(place),
                            name: field.clone(),
                            access_pos: index.pos,
                            rhs: value,
                            update: update.as_ref().map(|op| (op.op, op.op_pos)),
                        };
                    } else {
                        let mut value = std::mem::replace(
                            rhs,
                            Expr {
                                pos: at,
                                kind: E::Literal(Value::Null),
                            },
                        );
                        if let Some(op) = update {
                            value = Expr {
                                pos: op.op_pos,
                                kind: E::update_value(op.op, place, value),
                            };
                        }
                        stmt.kind = S::Assign(l.name.clone(), l.scalar(value));
                    }
                } else {
                    self.expr(target)?;
                    self.expr(index)?;
                }
            }
            S::AssignProperty { target, rhs, .. } => {
                self.expr(target)?;
                self.expr(rhs)?;
            }
            S::Print(values) => {
                for e in values {
                    self.expr(e)?;
                }
            }
            S::Try(a, b) => {
                self.list(a)?;
                self.list(b)?;
            }
            S::If(test, a, b) => {
                self.expr(test)?;
                self.list(a)?;
                self.list(b)?;
            }
            S::Block(body) => self.list(body)?,
            S::While(test, body) | S::DoWhile(test, body) => {
                self.expr(test)?;
                self.list(body)?;
            }
            S::For {
                init,
                test,
                step,
                body,
            } => {
                if let Some(s) = init {
                    if matches!(
                        &s.kind,
                        S::Define(
                            _,
                            _,
                            Expr {
                                kind: E::Unary("&", _),
                                ..
                            }
                        )
                    ) {
                        return Err(s
                            .pos
                            .error("declare the borrow in a block, not a for header"));
                    }
                    self.stmt(s)?;
                }
                self.expr(test)?;
                if let Some(s) = step {
                    self.stmt(s)?;
                }
                self.list(body)?;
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
            S::Switch(value, arms) => {
                self.expr(value)?;
                for arm in arms {
                    if let Some(e) = &mut arm.test {
                        self.expr(e)?;
                    }
                    self.list(&mut arm.body)?;
                }
            }
            S::Function(..) | S::StructDecl(..) | S::Break | S::Continue => {}
        }
        Ok(())
    }
    fn expr(&mut self, e: &mut Expr) -> Result<()> {
        let pos = e.pos;
        match &mut e.kind {
            E::Index(base, index) if raw(base).is_some() => {
                let (_, at) = raw(base).unwrap();
                self.expr(index)?;
                let offset = take_expr(index);
                let site = self
                    .accesses
                    .get(&at)
                    .ok_or_else(|| at.error("unresolved scoped borrow"))?;
                *e = site.loan.reference(e.pos, Some(offset), site.in_bounds);
            }
            E::Property(_, field) if field == "length" && self.accesses.contains_key(&pos) => {
                let loan = &self.accesses[&pos].loan;
                e.kind = if let Some(width) = loan.interval.width() {
                    E::Literal(Value::Int(width))
                } else {
                    let end = name(&loan.span.as_ref().unwrap().end, pos);
                    let start = name(loan.index.as_ref().unwrap(), pos);
                    E::Binary("-", Box::new(end), Box::new(start))
                };
            }
            E::Unary("#raw" | "&", _) => return Err(e.pos.error("unresolved scoped borrow")),
            E::Unary(_, a) | E::Property(a, _) => self.expr(a)?,
            E::ShortCircuit(_, a, b) | E::Binary(_, a, b) | E::Index(a, b) => {
                self.expr(a)?;
                self.expr(b)?;
            }
            E::Choose(t, a, b) => {
                self.expr(t)?;
                self.expr(a)?;
                self.expr(b)?;
            }
            E::Record(_, fields) => {
                for f in fields {
                    self.expr(&mut f.value)?;
                }
            }
            E::Call(_, args) | E::MethodCall { args, .. } | E::Arithmetic(_, args) => {
                for v in &mut args.values {
                    self.expr(v)?;
                }
            }
            E::Array(values) | E::Template(values) | E::Spread(_, values) => {
                for v in values {
                    self.expr(v)?;
                }
            }
            E::Name(_) | E::Literal(_) => {}
        }
        if matches!(e.kind, E::Arithmetic(..)) && self.builtin_only.remove(&pos) {
            e.kind.restrict_arithmetic();
        }
        if self.scalars.remove(&pos) {
            *e = intrinsic("#loan_scalar", vec![e.clone()], pos);
        }
        self.guard(pos, e);
        Ok(())
    }
}

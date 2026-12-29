//! Bounded, call-site-specific effects. Replay a small acyclic CFG on the
//! caller's abstract heap. No JX code runs and no VM state is consulted.
use super::*;
use crate::syntax::{CallArgs, bind_named};

impl<'a> Body<'a, '_> {
    pub(super) fn call(
        &mut self,
        s: &mut State,
        e: &Expr,
        name: &str,
        args: &CallArgs,
        mut values: Vec<Option<Known>>,
    ) -> Result<Option<Known>> {
        // Operands were evaluated above the call boundary. Loan guards only
        // validate an index or compare identities; they do not mutate JX data.
        if matches!(e.kind, Expression::Call(..))
            && let Some(kind) = crate::vm::loan::Kind::from_name(name)
        {
            use crate::vm::loan::Kind;
            return Ok(match kind {
                Kind::Offset => match (values[0], values[2]) {
                    (Some(Known::Index(start)), Some(Known::Index(i))) => {
                        start.checked_add(i).map(Known::Index)
                    }
                    _ => None,
                },
                _ => values[kind.arity() - 1],
            });
        }
        let target = if matches!(e.kind, Expression::Call(..)) {
            let shadowed = match self.defaults {
                Some(params) => params
                    .iter()
                    .flat_map(Param::bound_names)
                    .any(|(n, _)| n == name),
                None => self.graph.slot(self.pc, name).is_some(),
            };
            if shadowed {
                return self.unknown_call(s, e.pos);
            }
            self.program.symbol(self.module, name)
        } else {
            let receiver = values.first().copied().flatten().and_then(Known::reference);
            if args.named.is_empty()
                && let Some(array) = receiver.filter(|o| o.kind == Kind::Array)
            {
                match (name, values.len()) {
                    ("push", 2) => return self.push(s, receiver, values[1], e.pos),
                    ("pop", 1) => {
                        self.dirty = true;
                        let id = array.id;
                        if self.summarize && self.log(array, summary::Effect::Pop, e.pos) {
                            // The length is unknown, so no element fact survives.
                            s.lengths.remove(&id);
                            s.fields.retain(|(owner, p), _| {
                                *owner != id || matches!(p, Part::Field(_))
                            });
                            return Ok(None);
                        }
                        if matches!(id, Id::Arg(_)) {
                            s.clear_heap();
                            return Ok(None);
                        }
                        if let Some(n) = s.lengths.get_mut(&id).filter(|n| **n > 0) {
                            *n -= 1;
                            return Ok(s.fields.remove(&(id, Part::Index(*n))));
                        }
                        s.fields.retain(|(parent, _), _| *parent != id);
                        return Ok(None);
                    }
                    _ => {}
                }
            }
            let Some(Kind::Class(class)) = receiver.map(|o| o.kind) else {
                return self.unknown_call(s, e.pos);
            };
            let routes = &self.program.routes;
            let declaring = self
                .name
                .and_then(|n| n.strip_prefix('#')?.split_once('.'))
                .and_then(|(owner, _)| routes.class(self.module, owner));
            let Some(route) = routes.resolve(class, name, declaring) else {
                return self.unknown_call(s, e.pos);
            };
            let mut actual = receiver;
            for field in route.fields {
                actual = s.lookup(actual, Part::Field(field.into()));
            }
            if actual.is_none() {
                return self.unknown_call(s, e.pos);
            }
            values[0] = actual.map(Known::Ref);
            self.program.symbol(route.module, &route.name)
        };
        let id = match target {
            Some(Symbol::Scalar) => return Ok(None),
            Some(Symbol::Function(id)) => id,
            _ => return self.unknown_call(s, e.pos),
        };
        let f = &self.program.functions[id];
        if !args.spreads.is_empty() || f.params.last().is_some_and(|p| p.rest) {
            return self.unknown_call(s, e.pos);
        }
        self.analysis.charge(f.params.len() + 1, e.pos)?;
        let Ok(order) = bind_named(
            name,
            &f.names,
            Param::required_count(f.params),
            values.len(),
            &args.named,
            e.pos,
        ) else {
            return self.unknown_call(s, e.pos);
        };
        // An explicitly supplied unknown is NOT an omitted argument.
        let mut actual = vec![None; f.params.len()];
        for (slot, value) in order.into_iter().zip(values) {
            actual[slot] = Some(value);
        }
        let Some(graph) = f.plan.as_ref().filter(|_| {
            self.analysis.stack.len() < 10
                && self.analysis.nesting < 32
                && !self.analysis.stack.contains(&id)
        }) else {
            if self.analysis.apply_general
                && let Some(result) = self.use_general(s, id, &actual, e.pos)?
            {
                return Ok(result);
            }
            if !f.pure || actual.iter().any(Option::is_none) {
                self.unknown_call(s, e.pos)?;
            }
            return Ok(f.forwards.and_then(|i| actual[i].flatten()));
        };
        // Compare a summary only while diagnostics are recorded, never
        // while another summary is being computed.
        let before = (self.record && !self.summarize).then(|| s.clone());
        self.analysis.stack.push(id);
        if self.summarize {
            self.analysis.frames.push((id, e.pos));
        }
        let mut nested = Body::new(self.analysis, self.program, graph, f.module, Some(f.name));
        nested.expanded = true;
        nested.summarize = self.summarize;
        nested.scalar_result = f.scalar_result;
        nested.record = self.record;
        nested.diagnose = self.diagnose;
        let result = nested.expand(s, f, &actual);
        self.dirty |= nested.dirty;
        if self.summarize {
            self.analysis.frames.pop();
        }
        self.analysis.stack.pop();
        let result = result.map_err(|err| {
            e.pos.error(format!(
                "{}; in '{}' at {}:{}",
                err.message, f.name, self.program.modules[f.module].source, err.pos
            ))
        });
        if let Some(before) = before {
            self.observe(before, s, &result, id, &actual, e.pos)?;
        }
        let result = result?;
        if self.analysis.explain
            && let Some(Known::Ref(v)) = result
        {
            let what = if matches!(v.id, Id::Arg(_)) {
                "forwards parameter value"
            } else {
                "returns reference"
            };
            self.note(
                e.pos,
                format_args!(
                    "'{}' {what} from {} beyond the callee frame",
                    f.name,
                    self.location(v)
                ),
            )?;
        }
        Ok(result)
    }

    /// Bind supplied values and evaluated defaults to the callee's slots.
    pub(super) fn bind_params(
        &mut self,
        state: &mut State,
        f: &program::Function<'a>,
        values: &[Option<Option<Known>>],
    ) -> Result<()> {
        let mut slot = 0;
        self.defaults = Some(f.params);
        for (param, &supplied) in f.params.iter().zip(values) {
            let value = match supplied {
                Some(v) => v,
                None => self.value(state, param.default.as_ref().expect("arity checked"))?,
            };
            if let Some(pattern) = &param.pattern {
                self.pattern_effects(state, pattern)?;
                for v in state.pattern_values(value.and_then(Known::reference), pattern)? {
                    if let Some(v) = v {
                        state.vars.insert(slot, v);
                    }
                    slot += 1;
                }
            } else {
                if let Some(value) = value {
                    state.vars.insert(slot, value);
                }
                slot += 1;
            }
        }
        self.defaults = None;
        Ok(())
    }

    pub(super) fn expand(
        &mut self,
        caller: &mut State,
        f: &program::Function<'a>,
        values: &[Option<Option<Known>>],
    ) -> Result<Option<Known>> {
        // Isolate bindings, not the heap. Caller temporaries (including an
        // earlier argument) are roots even if the callee cannot name them.
        let mut state = std::mem::take(caller);
        let locals = std::mem::take(&mut state.vars);
        let cursors = std::mem::take(&mut state.cursors);
        let item = state.item.take();
        self.bind_params(&mut state, f, values)?;
        let graph = self.graph;
        let mut states = vec![None; graph.nodes.len()];
        states[graph.entry] = Some(state);
        let mut exit: Option<(State, Option<Known>)> = None;
        let diagnose = self.diagnose;
        let mut required = f.mandatory[graph.entry];
        for pc in (0..=graph.entry).rev() {
            let Some(mut state) = states[pc].take() else {
                continue;
            };
            self.pc = pc;
            let node = &graph.nodes[pc];
            self.analysis.charge(state.cost(), node.pos)?;
            self.diagnose = diagnose && required & (1 << pc) != 0;
            let result = self.step(&mut state)?;
            if node.next.is_empty() {
                if let Some((old, ret)) = &mut exit {
                    old.meet(&state);
                    if *ret != result {
                        *ret = None;
                    }
                } else {
                    exit = Some((state, result));
                }
                continue;
            }
            // Merging an unknown condition must not disable diagnostics on
            // a later operation common to both arms. A known test additionally
            // makes its taken successor mandatory if the test itself was.
            for (i, &next) in node.next.iter().enumerate() {
                if self.test.is_some_and(|b| b != (i == 0)) {
                    continue;
                }
                if self.test.is_some() && self.diagnose {
                    required |= f.mandatory[next];
                }
                if let Some(old) = &mut states[next] {
                    old.meet(&state);
                } else {
                    states[next] = Some(state.clone());
                }
            }
        }
        let (mut out, result) = exit.expect("a finite descending CFG always has an exit");
        out.vars = locals;
        out.cursors = cursors;
        out.item = item;
        *caller = out;
        Ok(result)
    }
}

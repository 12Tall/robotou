//! Observe-only function summaries (JX-RATTLE-SUMMARY, phase 1).
//!
//! A summary replays a small callee once with symbolic parameters and logs
//! its effects on the caller: writes through parameters, module bindings and
//! points where the heap must be forgotten. At each call the full analysis
//! expands, the summary is applied to a copy of the caller state and compared
//! with the expansion. Nothing here changes a diagnostic or a kept fact.
use super::*;
use std::collections::BTreeMap;
use std::fmt::Write as _;

#[cfg(test)]
mod tests;

/// Budget for computing one summary. It never draws on the main budget.
pub(super) const SUMMARY_BUDGET: usize = 1_000_000;

#[derive(Clone)]
pub(super) enum Effect {
    // Part `None` is a write at an unknown index of an array parameter.
    Store(usize, Option<Part>, Option<Known>, &'static str),
    Push(usize, Option<Known>),
    Pop(usize),
    Global(usize, Option<Known>),
    // An unresolved call or write: forget the heap and mutable bindings.
    Forget,
}

#[derive(Clone)]
pub(super) struct Logged {
    pub effect: Effect,
    pub pos: Pos,
    // Reached on every path through the callee.
    pub mandatory: bool,
    // Nested expansions inside the callee, outermost first: (function, call).
    pub frames: Vec<(usize, Pos)>,
}

#[derive(Default)]
pub(super) struct Log {
    pub effects: Vec<Logged>,
    pub unavailable: Option<&'static str>,
}

#[derive(Clone, Default)]
pub(super) struct Summary {
    effects: Vec<Logged>,
    // Must facts for written parameter fields and bindings at the return.
    fields: BTreeMap<(usize, Part), Option<Known>>,
    globals: BTreeMap<usize, Option<Known>>,
    result: Option<usize>,
}

impl Summary {
    // What the effects may touch, regardless of values and positions.
    fn effect_keys(&self) -> std::collections::BTreeSet<(u8, usize, Option<Part>)> {
        self.effects
            .iter()
            .map(|w| match &w.effect {
                Effect::Store(i, part, ..) => (0, *i, part.clone()),
                Effect::Push(i, _) => (1, *i, None),
                Effect::Pop(i) => (2, *i, None),
                Effect::Global(cell, _) => (3, *cell, None),
                Effect::Forget => (4, 0, None),
            })
            .collect()
    }
}

// One summary per callee and set of omitted (defaulted) parameters.
pub(super) type Key = (usize, u64);

#[derive(Default)]
pub(crate) struct Totals {
    pub compared: usize,
    pub agree: usize,
    pub weaker: usize,
    pub unavailable: usize,
    pub disagree: usize,
}

impl Totals {
    pub(crate) fn line(&self, label: &str) -> String {
        format!(
            "{label}: {} expanded {} compared; {} agree, {} less precise, {} not applicable, {} disagree",
            self.compared,
            if self.compared == 1 { "call" } else { "calls" },
            self.agree,
            self.weaker,
            self.unavailable,
            self.disagree
        )
    }
}

enum Outcome {
    Agree,
    Weaker,
    Unavailable(&'static str),
    Disagree(String),
}

fn arg(id: Id) -> Option<usize> {
    match id {
        Id::Arg(i) => Some(i),
        _ => None,
    }
}

impl<'a> Body<'a, '_> {
    fn record_effect(&mut self, effect: Effect, pos: Pos) {
        let frames = self.analysis.frames.clone();
        let mandatory = self.diagnose;
        if let Some(log) = &mut self.analysis.log {
            log.effects.push(Logged {
                effect,
                pos,
                mandatory,
                frames,
            });
        }
    }

    /// A write through a parameter while a summary is computed. Returns true
    /// when it was logged, so the caller must not forget the heap.
    pub(super) fn log(
        &mut self,
        owner: Origin,
        effect: impl FnOnce(usize) -> Effect,
        pos: Pos,
    ) -> bool {
        let Some(i) = arg(owner.id) else {
            return false;
        };
        self.record_effect(effect(i), pos);
        true
    }

    pub(super) fn log_global(&mut self, cell: usize, value: Option<Known>, pos: Pos) {
        self.record_effect(Effect::Global(cell, value), pos);
    }

    pub(super) fn log_forget(&mut self, pos: Pos) {
        self.record_effect(Effect::Forget, pos);
    }

    pub(super) fn unavailable(&mut self, reason: &'static str) {
        if let Some(log) = &mut self.analysis.log {
            log.unavailable.get_or_insert(reason);
        }
    }

    fn summary(&mut self, key: Key) -> Rc<std::result::Result<Summary, &'static str>> {
        if let Some(s) = self.analysis.summaries.get(&key) {
            return Rc::clone(s);
        }
        let computed = Rc::new(self.compute(key));
        self.analysis.summaries.insert(key, Rc::clone(&computed));
        computed
    }

    fn compute(&mut self, (id, omitted): Key) -> std::result::Result<Summary, &'static str> {
        let program = self.program;
        let f = &program.functions[id];
        let graph = f.plan.as_ref().ok_or("callee is not expandable")?;
        if f.params.iter().any(|p| p.pattern.is_some() || p.rest) {
            return Err("destructured or rest parameter");
        }
        // Omitted parameters evaluate their defaults inside the callee.
        let actual = symbolic(f, omitted);
        // Context-free: own budget, stack and nesting, no diagnostics or notes.
        let a = &mut *self.analysis;
        let budget = std::mem::replace(&mut a.budget, SUMMARY_BUDGET);
        let stack = std::mem::replace(&mut a.stack, vec![id]);
        let nesting = std::mem::replace(&mut a.nesting, 0);
        let frames = std::mem::take(&mut a.frames);
        let log = a.log.replace(Log::default());
        let mut state = State::default();
        let mut nested = Body::new(a, program, graph, f.module, Some(f.name));
        nested.expanded = true;
        nested.summarize = true;
        nested.record = false;
        nested.scalar_result = f.scalar_result;
        let result = nested.expand(&mut state, f, &actual);
        let a = &mut *self.analysis;
        let produced = std::mem::replace(&mut a.log, log).unwrap_or_default();
        a.budget = budget;
        a.stack = stack;
        a.nesting = nesting;
        a.frames = frames;
        let result = result.map_err(|_| "summary budget exceeded")?;
        if let Some(reason) = produced.unavailable {
            return Err(reason);
        }
        let mut fields = BTreeMap::new();
        let mut globals = BTreeMap::new();
        for w in &produced.effects {
            match &w.effect {
                Effect::Store(i, Some(part), ..) => {
                    let value = state.fields.get(&(Id::Arg(*i), part.clone())).copied();
                    fields.insert((*i, part.clone()), value);
                }
                Effect::Global(cell, _) => {
                    globals.insert(*cell, state.globals.get(cell).copied());
                }
                _ => {}
            }
        }
        Ok(Summary {
            effects: produced.effects,
            fields,
            globals,
            result: result.and_then(Known::reference).and_then(|r| arg(r.id)),
        })
    }

    // Translate a callee value to the caller. Callee allocations are unknown.
    fn map(value: Option<Known>, actual: &[Option<Known>]) -> Option<Known> {
        match value? {
            Known::Ref(o) => actual.get(arg(o.id)?).copied().flatten(),
            scalar => Some(scalar),
        }
    }

    // Locations are written relative to the module of the writing function,
    // as the expansion writes them from inside that function.
    fn cycle(
        &self,
        s: &State,
        owner: Origin,
        value: Option<Known>,
        operation: &str,
        module: usize,
    ) -> Option<String> {
        let location = |o: Origin| {
            if o.module == module {
                o.pos.to_string()
            } else {
                format!("{}:{}", self.program.modules[o.module].source, o.pos)
            }
        };
        let Some(Known::Ref(rhs)) = value else {
            return None;
        };
        if !s.reaches(rhs, owner, &[]) {
            return None;
        }
        let reason = if rhs.id == owner.id {
            format!(
                "a container cannot contain itself (target at {})",
                location(owner)
            )
        } else {
            format!(
                "target at {}, stored value at {} already contains that target",
                location(owner),
                location(rhs)
            )
        };
        Some(format!(
            "safety: {operation} would create a cycle if reached; {reason}"
        ))
    }

    // The message the expansion would raise, with one suffix per frame.
    fn wrap(&self, base: String, w: &Logged, callee: &program::Function<'_>) -> String {
        let mut out = base;
        let mut at = w.pos;
        for &(id, call) in w.frames.iter().rev() {
            let f = &self.program.functions[id];
            let source = &self.program.modules[f.module].source;
            write!(out, "; in '{}' at {source}:{at}", f.name).unwrap();
            at = call;
        }
        write!(
            out,
            "; in '{}' at {}:{at}",
            callee.name, self.program.modules[callee.module].source
        )
        .unwrap();
        out
    }

    fn apply(
        &self,
        s: &mut State,
        summary: &Summary,
        callee_id: usize,
        supplied: &[Option<Option<Known>>],
        diagnose: bool,
    ) -> std::result::Result<(Option<Known>, Option<String>), &'static str> {
        let callee = &self.program.functions[callee_id];
        // Omitted parameters never name a caller value.
        let actual: Vec<Option<Known>> = supplied.iter().map(|v| v.flatten()).collect();
        // Writes assume distinct parameters. Every supplied reference must be
        // a distinct container, and every write target a known one.
        let mut owners = HashSet::new();
        for w in &summary.effects {
            if let Effect::Store(i, ..) | Effect::Push(i, _) | Effect::Pop(i) = w.effect {
                owners.insert(i);
            }
        }
        let mut seen = HashSet::new();
        for (i, v) in actual.iter().enumerate() {
            match v {
                Some(Known::Ref(o)) => {
                    if matches!(o.id, Id::Selection(_)) && owners.contains(&i) {
                        return Err("write target is an array selection");
                    }
                    if !seen.insert(o.id) {
                        return Err("arguments may alias");
                    }
                }
                _ if owners.contains(&i) => return Err("write target is not a known container"),
                _ => {}
            }
        }
        let owner = |i: usize| match actual[i] {
            Some(Known::Ref(o)) => o,
            _ => unreachable!("write targets were checked above"),
        };
        let writer = |w: &Logged| {
            let id = w.frames.last().map_or(callee_id, |&(id, _)| id);
            self.program.functions[id].module
        };
        let mut error = None;
        for w in &summary.effects {
            let check = diagnose && w.mandatory && error.is_none();
            match &w.effect {
                Effect::Store(i, part, value, operation) => {
                    let owner = owner(*i);
                    let value = Self::map(*value, &actual);
                    let module = writer(w);
                    if check && let Some(base) = self.cycle(s, owner, value, operation, module) {
                        error = Some(self.wrap(base, w, callee));
                    }
                    // As in the expansion: a caller parameter may alias anything.
                    // A summary being computed assumes distinct parameters.
                    if arg(owner.id).is_some() && !self.summarize {
                        s.clear_heap();
                    }
                    match part {
                        Some(p) if w.mandatory => s.set(owner.id, p.clone(), value),
                        Some(p) => {
                            s.fields.remove(&(owner.id, p.clone()));
                        }
                        None => s.fields.retain(|(id, _), _| *id != owner.id),
                    }
                }
                Effect::Push(i, value) => {
                    let owner = owner(*i);
                    let value = Self::map(*value, &actual);
                    let module = writer(w);
                    if check && let Some(base) = self.cycle(s, owner, value, "array push", module) {
                        error = Some(self.wrap(base, w, callee));
                    }
                    match s.lengths.get(&owner.id).copied() {
                        Some(n) if w.mandatory => {
                            s.set(owner.id, Part::Index(n), value);
                            s.lengths.insert(owner.id, n + 1);
                        }
                        _ => {
                            s.lengths.remove(&owner.id);
                        }
                    }
                }
                Effect::Pop(i) => {
                    let owner = owner(*i);
                    match s.lengths.get(&owner.id).copied() {
                        _ if arg(owner.id).is_some() && !self.summarize => s.clear_heap(),
                        Some(n) if w.mandatory && n > 0 => {
                            s.lengths.insert(owner.id, n - 1);
                            s.fields.remove(&(owner.id, Part::Index(n - 1)));
                        }
                        Some(0) if w.mandatory => {
                            s.fields.retain(|(id, _), _| *id != owner.id);
                        }
                        _ => {
                            s.lengths.remove(&owner.id);
                            s.fields.retain(|(id, p), _| {
                                *id != owner.id || matches!(p, Part::Field(_))
                            });
                        }
                    }
                }
                Effect::Global(cell, value) => match Self::map(*value, &actual) {
                    Some(v) if w.mandatory => {
                        s.globals.insert(*cell, v);
                    }
                    _ => {
                        s.globals.remove(cell);
                    }
                },
                Effect::Forget => {
                    s.clear_heap();
                    s.globals.retain(|id, _| !self.program.mutable.contains(id));
                }
            }
        }
        for ((i, part), value) in &summary.fields {
            let owner = owner(*i);
            s.set(owner.id, part.clone(), Self::map(*value, &actual));
        }
        for (cell, value) in &summary.globals {
            match Self::map(*value, &actual) {
                Some(v) => s.globals.insert(*cell, v),
                None => s.globals.remove(cell),
            };
        }
        Ok((summary.result.and_then(|i| actual[i]), error))
    }

    /// Compare the summaries of `id` with the expansion that just ran.
    pub(super) fn observe(
        &mut self,
        before: State,
        after: &State,
        expanded: &Result<Option<Known>>,
        id: usize,
        supplied: &[Option<Option<Known>>],
        pos: Pos,
    ) -> Result<()> {
        let program = self.program;
        let callee = &program.functions[id];
        let key = (id, omitted(supplied));
        let diagnose = self.record && self.diagnose;
        let check = |body: &Self,
                     summary: &std::result::Result<Summary, &'static str>,
                     diagnose| {
            match summary {
                Err(reason) => Outcome::Unavailable(reason),
                Ok(summary) => {
                    let mut state = before.clone();
                    match body.apply(&mut state, summary, id, supplied, diagnose) {
                        Err(reason) => Outcome::Unavailable(reason),
                        Ok((result, error)) => compare(&state, after, result, expanded, error, pos),
                    }
                }
            }
        };
        let small = self.summary(key);
        let outcome = check(self, &small, diagnose);
        // A general summary never diagnoses: its effects are all possible ones.
        let general = self.general(key);
        let wide = check(self, &general, false);
        let name = callee.name.trim_end_matches("#borrow");
        let text = tally(&mut self.analysis.totals, outcome, name);
        let wide = tally(&mut self.analysis.general_totals, wide, name);
        self.note(pos, format_args!("summary of '{name}' {text}"))?;
        if wide.starts_with("disagrees") {
            self.note(pos, format_args!("general summary of '{name}' {wide}"))?;
        }
        Ok(())
    }

    fn general(&mut self, key: Key) -> Rc<std::result::Result<Summary, &'static str>> {
        if let Some(s) = self.analysis.general.get(&key) {
            return Rc::clone(s);
        }
        let id = key.0;
        if self.analysis.computing.contains(&id) {
            // A call back into a summary being computed uses its provisional
            // summary, and whatever consults it cannot be cached yet.
            self.analysis.consulted.push(id);
            return self
                .analysis
                .provisional
                .get(&key)
                .cloned()
                .unwrap_or_else(|| Rc::new(Err("recursive call")));
        }
        // Recursive groups: start with no effects at the recursive calls and
        // repeat until the effects found are already assumed. Effects only
        // grow, so this settles; a provisional summary claims no facts.
        let outer = std::mem::take(&mut self.analysis.consulted);
        let mut assumed = Summary::default();
        let mut computed = Err("recursion did not settle");
        for _ in 0..8 {
            self.analysis.consulted.clear();
            self.analysis
                .provisional
                .insert(key, Rc::new(Ok(assumed.clone())));
            let result = self.compute_general(key);
            let recursive = self.analysis.consulted.contains(&id);
            let Ok(found) = result else {
                computed = result;
                break;
            };
            if !recursive || found.effect_keys().is_subset(&assumed.effect_keys()) {
                computed = Ok(found);
                break;
            }
            assumed = Summary {
                effects: found.effects,
                ..Summary::default()
            };
        }
        self.analysis.provisional.remove(&key);
        let consulted = std::mem::replace(&mut self.analysis.consulted, outer);
        let others: Vec<_> = consulted.into_iter().filter(|&c| c != id).collect();
        let computed = Rc::new(computed);
        if others.is_empty() {
            self.analysis.general.insert(key, Rc::clone(&computed));
        } else {
            self.analysis.consulted.extend(others);
        }
        computed
    }

    /// A summary for any function: the fixpoint solver runs the whole body
    /// with symbolic parameters. Every effect is a possible one, so applying
    /// it forgets what the callee may write, then restores what holds at
    /// every return. It can never report a cycle by itself.
    fn compute_general(
        &mut self,
        (id, omitted): Key,
    ) -> std::result::Result<Summary, &'static str> {
        let program = self.program;
        let f = &program.functions[id];
        if f.params.iter().any(|p| p.rest) {
            return Err("rest parameter");
        }
        if self.analysis.pool == 0 {
            return Err("summary budget exhausted");
        }
        let rebuilt;
        let graph = match &f.plan {
            Some(g) => g,
            None => {
                rebuilt = cfg::build(f.params, f.body).map_err(|_| "body too large")?;
                &rebuilt
            }
        };
        let actual = symbolic(f, omitted);
        let a = &mut *self.analysis;
        let allowed = a.pool.min(SUMMARY_BUDGET);
        let budget = std::mem::replace(&mut a.budget, allowed);
        let stack = std::mem::replace(&mut a.stack, vec![id]);
        let nesting = std::mem::replace(&mut a.nesting, 0);
        let frames = std::mem::take(&mut a.frames);
        let log = a.log.replace(Log::default());
        a.computing.insert(id);
        let mut nested = Body::new(a, program, graph, f.module, Some(f.name));
        nested.expanded = true;
        nested.summarize = true;
        nested.record = false;
        nested.scalar_result = f.scalar_result;
        let result = nested.solve_exit(f, &actual);
        let a = &mut *self.analysis;
        a.computing.remove(&id);
        let produced = std::mem::replace(&mut a.log, log).unwrap_or_default();
        a.pool = a.pool.saturating_sub(allowed - a.budget);
        a.budget = budget;
        a.stack = stack;
        a.nesting = nesting;
        a.frames = frames;
        let (state, result) = result.map_err(|_| "summary budget exceeded")?;
        if let Some(reason) = produced.unavailable {
            return Err(reason);
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut effects = vec![];
        let mut fields = BTreeMap::new();
        let mut globals = BTreeMap::new();
        for mut w in produced.effects {
            let key = match &w.effect {
                Effect::Store(i, part, ..) => (0, *i, part.clone()),
                Effect::Push(i, _) => (1, *i, None),
                Effect::Pop(i) => (2, *i, None),
                Effect::Global(cell, _) => (3, *cell, None),
                Effect::Forget => (4, 0, None),
            };
            if !seen.insert(key) {
                continue;
            }
            match &w.effect {
                Effect::Store(i, Some(part), ..) => {
                    let value = state.fields.get(&(Id::Arg(*i), part.clone())).copied();
                    fields.insert((*i, part.clone()), value);
                }
                Effect::Global(cell, _) => {
                    globals.insert(*cell, state.globals.get(cell).copied());
                }
                _ => {}
            }
            w.mandatory = false;
            effects.push(w);
        }
        Ok(Summary {
            effects,
            fields,
            globals,
            result: result.and_then(Known::reference).and_then(|r| arg(r.id)),
        })
    }

    // The meet of the states after every exit and the common returned value.
    fn solve_exit(
        &mut self,
        f: &program::Function<'a>,
        actual: &[Option<Option<Known>>],
    ) -> Result<(State, Option<Known>)> {
        let mut state = State {
            roots: (0..f.params.len()).map(Id::Arg).collect(),
            ..State::default()
        };
        self.bind_params(&mut state, f, actual)?;
        let states = self.solve(state)?;
        let graph = self.graph;
        let mut exit: Option<State> = None;
        let mut returned: Option<Option<Known>> = None;
        for (pc, input) in states.iter().enumerate() {
            let Some(input) = input else { continue };
            let node = &graph.nodes[pc];
            let returns = matches!(
                node.op,
                Op::Simple(Stmt {
                    kind: Statement::Return(..),
                    ..
                })
            );
            if !node.next.is_empty() && !returns {
                continue;
            }
            let mut out = input.clone();
            self.pc = pc;
            let value = self.step(&mut out)?;
            match &mut exit {
                Some(e) => {
                    e.meet(&out);
                }
                None => exit = Some(out),
            }
            returned = match returned {
                None => Some(value),
                Some(old) if old == value => Some(old),
                Some(_) => Some(None),
            };
        }
        Ok((exit.unwrap_or_default(), returned.flatten()))
    }

    /// While a summary is computed, a call that cannot be expanded uses the
    /// callee's general summary. Returns None when it does not apply.
    pub(super) fn use_general(
        &mut self,
        s: &mut State,
        id: usize,
        supplied: &[Option<Option<Known>>],
        pos: Pos,
    ) -> Result<Option<Option<Known>>> {
        let summary = self.general((id, omitted(supplied)));
        let Ok(summary) = &*summary else {
            return Ok(None);
        };
        let Ok((result, _)) = self.apply(s, summary, id, supplied, false) else {
            return Ok(None);
        };
        self.dirty = true;
        let name = self.program.functions[id].name.trim_end_matches("#borrow");
        if summary
            .effects
            .iter()
            .any(|w| matches!(w.effect, Effect::Forget))
        {
            self.note(
                pos,
                format_args!(
                    "summary of '{name}' contains unresolved call effects; runtime checks retained"
                ),
            )?;
        } else {
            self.note(
                pos,
                format_args!("call effects taken from the summary of '{name}'"),
            )?;
        }
        // Pass the callee's effects on in terms of this function's parameters.
        let actual: Vec<Option<Known>> = supplied.iter().map(|v| v.flatten()).collect();
        let through = |i: usize| match actual[i] {
            Some(Known::Ref(o)) => arg(o.id),
            _ => None,
        };
        for w in &summary.effects {
            let effect = match &w.effect {
                Effect::Store(j, part, _, op) => {
                    through(*j).map(|i| Effect::Store(i, part.clone(), None, op))
                }
                Effect::Push(j, _) => through(*j).map(|i| Effect::Push(i, None)),
                Effect::Pop(j) => through(*j).map(Effect::Pop),
                Effect::Global(cell, _) => Some(Effect::Global(*cell, None)),
                Effect::Forget => Some(Effect::Forget),
            };
            if let Some(effect) = effect {
                let frames = self.analysis.frames.clone();
                if let Some(log) = &mut self.analysis.log {
                    log.effects.push(Logged {
                        effect,
                        pos,
                        mandatory: false,
                        frames,
                    });
                }
            }
        }
        Ok(Some(result))
    }
}

fn omitted(supplied: &[Option<Option<Known>>]) -> u64 {
    supplied
        .iter()
        .enumerate()
        .filter(|(_, v)| v.is_none())
        .fold(0u64, |m, (i, _)| m | 1 << i.min(63))
}

// Symbolic arguments: one parameter origin per supplied, non-scalar parameter.
fn symbolic(f: &program::Function<'_>, omitted: u64) -> Vec<Option<Option<Known>>> {
    f.params
        .iter()
        .enumerate()
        .map(|(i, p)| {
            if omitted & (1 << i.min(63)) != 0 {
                return None;
            }
            let kind = match p.ty {
                Type::I32 | Type::I64 | Type::U64 | Type::Number | Type::Bool | Type::String => {
                    return Some(None);
                }
                Type::Array(..) | Type::DynArray(_) => Kind::Array,
                _ => Kind::Parameter,
            };
            Some(Some(Known::Ref(Origin {
                id: Id::Arg(i),
                module: f.module,
                pos: p.pos,
                kind,
            })))
        })
        .collect()
}

fn tally(totals: &mut Totals, outcome: Outcome, name: &str) -> String {
    totals.compared += 1;
    match outcome {
        Outcome::Agree => {
            totals.agree += 1;
            "agrees with expansion".to_string()
        }
        Outcome::Weaker => {
            totals.weaker += 1;
            "is less precise than expansion".to_string()
        }
        Outcome::Unavailable(reason) => {
            totals.unavailable += 1;
            format!("does not apply: {reason}")
        }
        Outcome::Disagree(detail) => {
            totals.disagree += 1;
            // Every test run doubles as a soundness check of the summaries.
            debug_assert!(false, "summary of '{name}' disagrees: {detail}");
            format!("disagrees with expansion: {detail}")
        }
    }
}

// The summary may know less than the expansion, never more or different.
fn compare(
    state: &State,
    after: &State,
    result: Option<Known>,
    expanded: &Result<Option<Known>>,
    error: Option<String>,
    pos: Pos,
) -> Outcome {
    match (expanded, error) {
        (Err(e), Some(m)) if e.message == m && e.pos == pos => Outcome::Agree,
        (Err(e), None) if e.message.starts_with("safety: ") => Outcome::Weaker,
        (Err(_), None) => Outcome::Unavailable("expansion stopped before a result"),
        (Err(e), Some(m)) => Outcome::Disagree(format!(
            "summary reports '{m}', expansion reports '{}'",
            e.message
        )),
        (Ok(_), Some(m)) => Outcome::Disagree(format!("summary reports '{m}', expansion succeeds")),
        (Ok(value), None) => {
            let extra = state
                .fields
                .iter()
                .any(|(k, v)| after.fields.get(k) != Some(v))
                || state
                    .lengths
                    .iter()
                    .any(|(k, v)| after.lengths.get(k) != Some(v))
                || state
                    .globals
                    .iter()
                    .any(|(k, v)| after.globals.get(k) != Some(v));
            if extra {
                Outcome::Disagree("summary keeps a fact the expansion does not".into())
            } else if result.is_some() && result != *value {
                Outcome::Disagree("summary returns a different value".into())
            } else if result == *value
                && state.fields.len() == after.fields.len()
                && state.lengths.len() == after.lengths.len()
                && state.globals.len() == after.globals.len()
            {
                Outcome::Agree
            } else {
                Outcome::Weaker
            }
        }
    }
}

//! Flow-sensitive checks for declared and inferred nullable scalars. Facts belong to
//! lexical slots. A branch can export a fact only along a continuing path.
use super::*;
use Expression as E;
use Statement as S;
use std::{
    cell::{Cell, RefCell},
    cmp::Reverse,
    collections::VecDeque,
};

pub(crate) fn cast(op: &str) -> Option<(Type, bool)> {
    let (name, optional) = if let Some(name) = op.strip_prefix("#?") {
        (name, true)
    } else {
        (op.strip_prefix("#!")?, false)
    };
    Some((Parser::primitive_type(name)?, optional))
}

// Preserve the scalar conversion boundary when the machine backend uses
// a tagged slot. A narrowed read yields the original unboxed scalar.
fn wrap(e: &mut Expr, ty: &Type, optional: bool) {
    let Type::Nullable(inner) = ty else { return };
    let (store, read) = match **inner {
        Type::I32 => ("#?i32", "#!i32"),
        Type::I64 => ("#?i64", "#!i64"),
        Type::Number => ("#?f64", "#!f64"),
        Type::Bool => ("#?bool", "#!bool"),
        Type::String => ("#?string", "#!string"),
        _ => unreachable!(),
    };
    let pos = e.pos;
    let kind = std::mem::replace(&mut e.kind, E::Literal(Value::Null));
    e.kind = E::Unary(
        if optional { store } else { read },
        Box::new(Expr { kind, pos }),
    );
}

// Work-list updates only move forward. A recursive declaration can
// return both an array and a read from itself. In that case a possible
// null result takes precedence over facts about the array's elements.
// A later non-null proof (e.g. a forward fallback) can still supersede it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum State {
    Unknown,
    NullableCallback,
    TypedArray(usize),
    NullableItems(Reverse<usize>),
    Maybe,
    PresentItems,
    Present,
}
use State::*;

impl State {
    fn carries_null(self) -> bool {
        matches!(self, Maybe | NullableCallback | NullableItems(_))
    }

    // Store the distance to the first nullable read. A smaller distance
    // overrides a deeper one, so recursive array factories still converge.
    fn item(self) -> Self {
        match self {
            NullableItems(Reverse(1)) => Maybe,
            NullableItems(Reverse(n)) => NullableItems(Reverse(n - 1)),
            TypedArray(1) | PresentItems => Present,
            TypedArray(n) => TypedArray(n - 1),
            _ => Unknown,
        }
    }

    fn depth(self) -> Option<usize> {
        match self {
            Maybe => Some(0),
            NullableItems(Reverse(n)) => Some(n),
            _ => None,
        }
    }

    fn stored(self, ty: &Type, callbacks: &HashSet<String>) -> Self {
        match ty {
            Type::Dynamic => self,
            Type::Named(name) if callbacks.contains(name) => NullableCallback,
            Type::Array(..) | Type::DynArray(_) => {
                let mut depth = 0;
                let mut t = ty;
                while let Type::Array(inner, _) | Type::DynArray(inner) = t {
                    depth += 1;
                    t = inner;
                }
                TypedArray(depth)
            }
            Type::Nullable(_) if self != Present => Maybe,
            _ => Present,
        }
    }
}

// Views of the same storage share an origin. An inner alias such as
// row = grid[i] has offset +1. Wrapping row in [row] shifts it by -1.
#[derive(Clone)]
struct View {
    // The optional index identifies the original argument storage, even
    // when the parameter has since been rebound to another array.
    origin: Rc<Option<usize>>,
    offset: isize,
    // Only the first subscript on a rest pack selects a caller argument.
    item: Option<usize>,
}

impl View {
    fn fresh() -> Self {
        Self {
            origin: Rc::new(None),
            offset: 0,
            item: None,
        }
    }

    // Replacing a slot leaves the old contents untouched. Shared
    // scalar initializers do not alias their enclosing arrays.
    fn distance(&self, view: &Self) -> Option<usize> {
        (self.offset >= 0 && self.offset >= view.offset && Rc::ptr_eq(&self.origin, &view.origin))
            .then(|| (self.offset - view.offset + 1) as usize)
    }

    fn include(&self, views: &mut Vec<Self>, shift: isize) {
        let offset = self.offset + shift;
        if !views.iter().any(|v| {
            v.offset == offset && v.item == self.item && Rc::ptr_eq(&self.origin, &v.origin)
        }) {
            views.push(Self {
                origin: Rc::clone(&self.origin),
                offset,
                item: self.item,
            });
        }
    }
}

#[derive(Clone)]
struct Slot {
    views: Vec<View>,
    literal_len: Option<usize>,
    // Shared: whole slot lists are copied at every branch.
    name: Rc<str>,
    ty: Rc<Type>,
    state: State,
    global: bool,
    mutable: bool,
    nullable: bool,
}
// For rest parameters None covers any element. Ordinary parameters have
// no selection. Never allocate storage proportional to a source index.
type Target = (usize, Option<usize>);
type WriteEffects = HashMap<(Target, Option<Target>), usize>;
type Arguments = HashMap<Target, Argument>;

// Defaults run in the declaring module. Keep their effects separate from
// the body so even an explicit null skips the corresponding expression.
#[derive(Clone, Default, PartialEq)]
struct DefaultEffect {
    nullable: HashSet<Option<usize>>,
    aliases: Vec<(usize, isize)>,
    writes: WriteEffects,
}

#[derive(Clone, Default)]
struct Argument {
    // Zero denotes a nullable scalar. Positive distances survive through
    // defaults like row = grid[0], value = row[0].
    depth: Option<usize>,
    views: Vec<View>,
}

impl Argument {
    fn include_depth(&mut self, depth: Option<usize>) {
        if let Some(depth) = depth {
            self.depth = Some(self.depth.map_or(depth, |n| n.min(depth)));
        }
    }

    fn include(&mut self, other: &Self) {
        self.include_depth(other.depth);
        for v in &other.views {
            v.include(&mut self.views, 0);
        }
    }

    fn projected_depth(&self, offset: isize, writes: &[View]) -> Option<usize> {
        // A scalar was captured by value. Its guards are handled by the
        // source trials, even when a later argument mutates its old array.
        let stored = self.depth.filter(|&d| d > 0);
        let updated = writes
            .iter()
            .flat_map(|base| self.views.iter().filter_map(move |v| base.distance(v)));
        stored
            .into_iter()
            .chain(updated)
            .min()?
            .checked_add_signed(-offset)
    }
}

// A literal contributes one entry per element. A nonliteral spread
// contributes one repeated element, with a known or runtime length.
struct Operand {
    value: Argument,
    width: Option<usize>,
    nullable_at: Option<Pos>,
}

#[derive(Clone)]
struct Signature {
    args: Vec<(String, Type)>,
    required: usize,
    rest: bool,
    defaults: Vec<(usize, DefaultEffect)>,
    // (destination, nullable source) -> shallowest write in subscripts.
    // None means the body alone can introduce a nullable element.
    writes: WriteEffects,
    result: State,
}

impl Signature {
    fn affects_arrays(&self) -> bool {
        !self.writes.is_empty() || self.defaults.iter().any(|(_, d)| !d.writes.is_empty())
    }

    // Compute the interval each operand can occupy in a successful call.
    // Fixed suffixes reserve space, even after multiple variable spreads.
    // Work is bounded by the signature, never by a declared array size.
    fn spread_arguments(
        &self,
        operands: &[Operand],
        args: &mut Arguments,
        flow: &Flow<'_>,
    ) -> Result<usize> {
        let fixed = self.args.len() - usize::from(self.rest);
        let mut known = 0usize;
        let mut last_gap = None;
        for (i, op) in operands.iter().enumerate() {
            if let Some(n) = op.width {
                known = known.saturating_add(n);
            } else {
                last_gap = Some(i);
            }
        }
        if (!self.rest && known > fixed) || (last_gap.is_none() && known < self.required) {
            // Leave arity errors to the normal call path.
            return Ok(fixed);
        }
        let mut prefix = 0;
        let mut variable = false;
        let track = self.affects_arrays();
        let tail: HashSet<_> = self
            .writes
            .keys()
            .flat_map(|&(dst, src)| [Some(dst), src])
            .flatten()
            .filter_map(|(param, item)| (self.rest && param == fixed).then_some(item))
            .collect();
        for (i, op) in operands.iter().enumerate() {
            if prefix >= fixed && tail.is_empty() {
                break;
            }
            let mut start = prefix;
            if last_gap.is_some_and(|gap| gap < i) {
                start += self.required.saturating_sub(known);
            }
            // A lone variable spread must supply any missing required
            // parameters. A successful call cannot skip that prefix.
            let mandatory = if variable {
                0
            } else if let Some(n) = op.width {
                n.min(fixed.saturating_sub(prefix))
            } else if last_gap == Some(i) {
                self.required.saturating_sub(known)
            } else {
                0
            };
            let first_gap = !variable && op.width.is_none();
            variable |= op.width.is_none();
            prefix = prefix.saturating_add(op.width.unwrap_or(0));
            if op.width == Some(0) {
                continue;
            }
            let end = if !variable {
                prefix.min(fixed)
            } else if self.rest {
                fixed
            } else {
                fixed - (known - prefix)
            };
            if let Some(pos) = op.nullable_at {
                let non_null =
                    |(_, ty): &(String, Type)| !matches!(ty, Type::Nullable(_) | Type::Dynamic);
                let rejected = if mandatory > 0 {
                    self.args[start..start + mandatory].iter().any(non_null)
                } else {
                    op.width.is_some()
                        && !self.rest
                        && start < end
                        && self.args[start..end].iter().all(non_null)
                };
                if rejected {
                    return Err(pos.error("nullable value requires a null check or ?? fallback"));
                }
            }
            if track {
                for slot in start..end {
                    let dst = args.entry((slot, None)).or_default();
                    flow.include_operand(dst, op, first_gap.then_some(slot - start));
                }
                if variable || prefix > fixed {
                    for &item in &tail {
                        if item.is_none_or(|n| {
                            let pos = fixed + n;
                            start <= pos && (variable || pos < prefix)
                        }) {
                            // Only aligned packs preserve indices. Recursion
                            // with shifted packs must not generate new indices
                            // on every inference pass.
                            let selected = item.filter(|_| first_gap && start == fixed);
                            let dst = args.entry((fixed, item)).or_default();
                            flow.include_operand(dst, op, selected);
                        }
                    }
                }
            }
        }
        Ok(known.max(self.required).min(fixed))
    }

    fn call_writes(
        &self,
        mut args: Arguments,
        guaranteed: Option<usize>,
        slots: &[Slot],
    ) -> Vec<View> {
        let mut bases = vec![];
        let active = |args: &Arguments, source: Option<Target>| {
            source.is_none_or(|key| args.get(&key).is_some_and(|a| a.depth == Some(0)))
        };
        let collect = |args: &Arguments, writes: &WriteEffects, bases: &mut Vec<View>| {
            for (&(dst, source), &depth) in writes {
                if active(args, source)
                    && let Some(arg) = args.get(&dst)
                {
                    for view in &arg.views {
                        view.include(bases, (depth - 1) as isize);
                    }
                }
            }
        };
        if !self.defaults.is_empty() {
            // Arrays are shared. An explicit argument evaluated later can
            // change what a default reads through an earlier argument.
            let mut prior = vec![];
            for slot in slots {
                if let NullableItems(Reverse(depth)) = slot.state {
                    for v in &slot.views {
                        v.include(&mut prior, (depth - 1) as isize);
                    }
                }
            }
            for (index, default) in &self.defaults {
                if guaranteed.map_or_else(|| args.contains_key(&(*index, None)), |n| *index < n) {
                    continue;
                }
                let mark = bases.len();
                collect(&args, &default.writes, &mut bases);
                prior.extend_from_slice(&bases[mark..]);
                let mut views = vec![];
                let mut depth = default
                    .nullable
                    .iter()
                    .any(|&src| active(&args, src.map(|i| (i, None))))
                    .then_some(0);
                for (src, offset) in &default.aliases {
                    if let Some(arg) = args.get(&(*src, None)) {
                        if let Some(d) = arg.projected_depth(*offset, &prior) {
                            depth = Some(depth.map_or(d, |old| old.min(d)));
                        }
                        for view in &arg.views {
                            view.include(&mut views, *offset);
                        }
                    }
                }
                // A variable spread can supply this slot or leave it out.
                args.entry((*index, None))
                    .or_default()
                    .include(&Argument { depth, views });
            }
        }
        collect(&args, &self.writes, &mut bases);
        bases
    }
}

#[derive(Clone)]
struct Flow<'a> {
    // Replaced in every live branch, and possible replacement values.
    replaced: HashSet<usize>,
    replacements: HashMap<usize, Argument>,
    callbacks: &'a HashSet<String>,
    functions: &'a HashMap<String, Rc<Signature>>,
    slots: Vec<Slot>,
    deferred: Vec<View>,
    result: Type,
    probe: Option<&'a Probe>,
}

#[derive(Clone)]
struct Global {
    ty: Type,
    mutable: bool,
    state: State,
}

// Keep declaration contracts, never branch facts, in the module/REPL cache.
// A plain i32 parameter matters even if its own module never mentions ?T.
#[derive(Clone, Default)]
pub(crate) struct Bindings {
    functions: HashMap<String, Rc<Signature>>,
    values: HashMap<String, Global>,
    // Inferred states of all module bindings after the latest check. Casts
    // inserted into any function depend on them.
    pub(crate) digest: u64,
}

impl Bindings {
    pub(crate) fn import(&mut self, source: &Self, item: &ImportName) {
        if let Some(signature) = source.functions.get(&item.exported) {
            self.functions
                .insert(item.name.clone(), Rc::clone(signature));
        }
        if let Some(value) = source.values.get(&item.exported) {
            self.values.insert(item.name.clone(), value.clone());
        }
    }

    pub(crate) fn extend(&mut self, other: Self) {
        self.functions.extend(other.functions);
        self.values.extend(other.values);
    }

    pub(crate) fn check(
        self,
        body: &mut [Stmt],
        syntax: bool,
        interfaces: &HashMap<String, Vec<InterfaceMethod>>,
        exports: Option<&HashSet<String>>,
        published: &mut Self,
    ) -> Result<()> {
        let callbacks: HashSet<_> = interfaces
            .iter()
            .filter_map(|(name, methods)| match methods.as_slice() {
                [sig] if sig.name == "call" && matches!(sig.result, Type::Nullable(_)) => {
                    Some(name.clone())
                }
                _ => None,
            })
            .collect();
        let active = syntax
            || body.iter().any(dynamic_transfer)
            || self
                .functions
                .values()
                .any(|f| f.result.carries_null() || f.affects_arrays())
            || self.values.values().any(|g| g.state.carries_null());
        let mut functions = self.functions;
        let mut globals = self.values;
        // Collect before visiting bodies so forward references work. A file
        // exposes only its exports. A successful REPL entry retains all names.
        let visible = |name: &str| exports.is_none_or(|set| set.contains(name));
        for stmt in body.iter() {
            match &stmt.kind {
                S::Function(name, params, result, _) if active || visible(name) => {
                    let signature = Rc::new(Signature {
                        args: params
                            .iter()
                            .map(|p| (p.name.clone(), p.ty.clone()))
                            .collect(),
                        required: params.iter().take_while(|p| p.default.is_none()).count(),
                        rest: params.last().is_some_and(|p| p.rest),
                        defaults: vec![],
                        writes: HashMap::new(),
                        result: Unknown.stored(result, &callbacks),
                    });
                    functions.insert(name.clone(), signature);
                }
                S::Define(p, mutable, _) if p.ty != Type::Dynamic => {
                    let binding = Global {
                        ty: p.ty.clone(),
                        mutable: *mutable,
                        state: Unknown.stored(&p.ty, &callbacks),
                    };
                    globals.insert(p.name.clone(), binding);
                }
                S::StructDecl(_, fields, _) if syntax => {
                    if let Some(field) = fields.iter().find(|f| matches!(f.ty, Type::Nullable(_))) {
                        return Err(field.pos.error("nullable fields are not supported"));
                    }
                }
                _ => {}
            }
        }
        if active {
            // Resolve forward fallbacks before recording writes. Newly
            // discovered effects can invalidate a caller's previous result.
            loop {
                infer(
                    body,
                    &mut functions,
                    &mut globals,
                    &callbacks,
                    Pass::Results,
                )?;
                if module_writes(body, &functions, &mut globals, &callbacks)? {
                    infer(
                        body,
                        &mut functions,
                        &mut globals,
                        &callbacks,
                        Pass::Functions,
                    )?;
                }
                if !infer(body, &mut functions, &mut globals, &callbacks, Pass::Writes)? {
                    break;
                }
            }
            check_body(body, &functions, global_slots(&globals), &callbacks)?;
        }
        let mut states: Vec<_> = globals
            .iter()
            .map(|(name, g)| (name, g.mutable, g.state))
            .collect();
        states.sort_unstable_by(|a, b| a.0.cmp(b.0));
        published.digest = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::hash::DefaultHasher::new();
            (active, states).hash(&mut hasher);
            hasher.finish()
        };
        for stmt in body {
            match &stmt.kind {
                S::Function(name, ..) if visible(name) => {
                    published
                        .functions
                        .insert(name.clone(), Rc::clone(&functions[name]));
                }
                S::Define(p, ..) if visible(&p.name) => {
                    if let Some(binding) = globals.get(&p.name) {
                        published.values.insert(p.name.clone(), binding.clone());
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

// These passes collect result and write facts without inserting runtime
// casts or changing the dynamic dispatch of the function being probed.
#[derive(Default)]
struct Probe {
    result: Cell<Option<State>>,
    reads: RefCell<HashSet<String>>,
    may_write: Cell<bool>,
    wrote_array: Cell<bool>,
    rest: Cell<Option<usize>>,
    rest_reads: RefCell<HashSet<Target>>,
    rest_source: Cell<Option<Target>>,
    writes: RefCell<HashMap<Target, usize>>,
}

impl Probe {
    // Evaluate a default with only earlier parameters in scope. Each
    // trial is isolated: a supplied argument bypasses all of these writes.
    fn default_effect(
        &self,
        initial: &Flow<'_>,
        dynamic: &[(usize, usize)],
        expr: &mut Expr,
    ) -> Result<DefaultEffect> {
        let mut effect = DefaultEffect::default();
        let mut views = vec![];
        initial.views(expr, 0, &mut views);
        for v in views {
            if let Some(i) = *v.origin {
                effect.aliases.push((i, v.offset));
            }
        }
        // Limit trials to names read by this expression. A long chain of
        // defaults must not retry every source read by earlier defaults.
        let probe = Probe::default();
        let initial = Flow {
            probe: Some(&probe),
            ..initial.clone()
        };
        let mut evaluate = |mut flow: Flow<'_>, source| -> Result<()> {
            if flow.expr(expr)? == Maybe {
                effect.nullable.insert(source);
            }
            for (dst, depth) in probe.writes.take() {
                if Some(dst.0) != source {
                    effect
                        .writes
                        .insert((dst, source.map(|i| (i, None))), depth);
                }
            }
            Ok(())
        };
        evaluate(initial.clone(), None)?;
        for &(source, slot) in dynamic {
            if probe.reads.borrow().contains(&*initial.slots[slot].name) {
                let mut trial = initial.clone();
                trial.slots[slot].state = Maybe;
                trial.slots[slot].nullable = true;
                evaluate(trial, Some(source))?;
            }
        }
        self.reads.borrow_mut().extend(probe.reads.into_inner());
        Ok(effect)
    }

    // Isolate each source so guards, reassignment and ?? use the same
    // flow rules as an explicit ?T annotation. Ordinary functions with no
    // array writes need no additional walks, even with many parameters.
    fn write_effects(
        &self,
        initial: Option<Flow<'_>>,
        dynamic: &[(usize, usize)],
        block: &mut [Stmt],
    ) -> Result<WriteEffects> {
        let mut effects = WriteEffects::new();
        for (dst, depth) in self.writes.take() {
            effects.insert((dst, None), depth);
        }
        if let Some(initial) = initial.filter(|_| self.may_write.get()) {
            for &(source, slot) in dynamic {
                if !self.reads.borrow().contains(&*initial.slots[slot].name) {
                    continue;
                }
                let mut trial = initial.clone();
                trial.slots[slot].state = Maybe;
                trial.slots[slot].nullable = true;
                trial.block(block)?;
                for (dst, depth) in self.writes.take() {
                    if dst.0 != source && effects.get(&(dst, None)).is_none_or(|d| depth < *d) {
                        effects.insert((dst, Some((source, None))), depth);
                    }
                }
            }
            for source in self.rest_reads.take() {
                self.rest_source.set(Some(source));
                initial.clone().block(block)?;
                for (dst, depth) in self.writes.take() {
                    if effects.get(&(dst, None)).is_none_or(|d| depth < *d) {
                        effects.insert((dst, Some(source)), depth);
                    }
                }
            }
            self.rest_source.set(None);
        }
        Ok(effects)
    }
}

pub(super) fn return_source(stmt: &Stmt) -> bool {
    let S::Function(_, _, Type::Dynamic, body) = &stmt.kind else {
        return false;
    };
    fn has_null(e: &Expr) -> bool {
        match &e.kind {
            E::Literal(Value::Null) => true,
            E::Choose(_, yes, no) => has_null(yes) || has_null(no),
            E::ShortCircuit("??", _, right) => has_null(right),
            _ => false,
        }
    }
    let mut source = false;
    let mut returns = false;
    visit_returns(body, &mut |e| {
        returns = true;
        source |= has_null(e);
    });
    source || (returns && falls_through(body))
}

fn global_slots(globals: &HashMap<String, Global>) -> Vec<Slot> {
    globals
        .iter()
        .map(|(name, g)| Slot {
            views: vec![View::fresh()],
            literal_len: None,
            name: name.as_str().into(),
            state: g.state,
            nullable: g.state == Maybe,
            ty: Rc::new(g.ty.clone()),
            mutable: g.mutable,
            global: true,
        })
        .collect()
}

// Run initializers in source order without inserting any runtime guards.
// Only publish storage affected by nullable writes, never branch facts.
fn module_writes(
    body: &mut [Stmt],
    functions: &HashMap<String, Rc<Signature>>,
    globals: &mut HashMap<String, Global>,
    callbacks: &HashSet<String>,
) -> Result<bool> {
    let probe = Probe::default();
    let mut top = Flow {
        replaced: HashSet::new(),
        replacements: HashMap::new(),
        deferred: Vec::new(),
        callbacks,
        functions,
        slots: global_slots(globals),
        probe: Some(&probe),
        result: Type::Dynamic,
    };
    for stmt in body {
        let mark = top.slots.len();
        top.stmt(stmt)?;
        for slot in &mut top.slots[mark..] {
            slot.global = true;
        }
    }
    top.finish_writes(0);
    if !probe.wrote_array.get() {
        return Ok(false);
    }
    let mut changed = false;
    for slot in top.slots {
        if matches!(slot.state, NullableItems(_))
            && globals
                .get(&*slot.name)
                .is_none_or(|g| g.state != slot.state)
        {
            globals.insert(
                slot.name.to_string(),
                Global {
                    ty: Rc::unwrap_or_clone(slot.ty),
                    mutable: slot.mutable,
                    state: slot.state,
                },
            );
            changed = true;
        }
    }
    Ok(changed)
}

#[derive(Clone, Copy, PartialEq)]
enum Pass {
    Results,
    Functions,
    Writes,
}

fn rest_index(index: &Expr) -> Option<usize> {
    match index.kind {
        E::Literal(Value::Int(n)) => usize::try_from(n).ok(),
        _ => None,
    }
}

fn dynamic_param(p: &Param) -> bool {
    p.ty == Type::Dynamic && p.pattern.is_none()
}

// Even without ?T, an explicit null or a default can be copied between
// parameters. Standalone editor buffers and linked modules need this pass.
pub(super) fn dynamic_transfer(stmt: &Stmt) -> bool {
    matches!(&stmt.kind, S::Function(_, params, _, _)
        if params.iter().any(|p| p.rest && dynamic_param(p))
            || params.iter().filter(|p| dynamic_param(p)).nth(1).is_some())
}

// Forward references and mutually recursive calls use a work list. A
// newly discovered result revisits only the declarations that read it.
fn infer(
    body: &mut [Stmt],
    functions: &mut HashMap<String, Rc<Signature>>,
    globals: &mut HashMap<String, Global>,
    callbacks: &HashSet<String>,
    pass: Pass,
) -> Result<bool> {
    let mut changed = false;
    let mut pending = VecDeque::new();
    let mut queued = vec![false; body.len()];
    for (i, stmt) in body.iter().enumerate() {
        let candidate = match &stmt.kind {
            S::Function(_, params, _, _) if pass == Pass::Writes => {
                params.iter().any(dynamic_param)
            }
            S::Function(name, _, Type::Dynamic, _) => {
                Rc::make_mut(functions.get_mut(name).unwrap()).result = Unknown;
                true
            }
            // Ordinary dynamic placeholders (let a = null) do not impose
            // a contract. Follow bindings that can propagate existing facts.
            S::Define(p, _, e) => {
                if pass == Pass::Results && p.ty == Type::Dynamic {
                    globals.remove(&p.name);
                }
                pass == Pass::Results
                    && p.ty == Type::Dynamic
                    && matches!(
                        e.kind,
                        E::Name(_)
                            | E::Call(..)
                            | E::MethodCall { .. }
                            | E::Array(_)
                            | E::Spread(SpreadKind::Array(_), _)
                            | E::Index(..)
                    )
            }
            _ => false,
        };
        if candidate {
            queued[i] = true;
            pending.push_back(i);
        }
    }
    let mut users: HashMap<String, Vec<usize>> = HashMap::new();
    let mut registered = vec![false; body.len()];
    let mut slots = global_slots(globals);
    while let Some(i) = pending.pop_front() {
        queued[i] = false;
        let probe = Probe::default();
        let mut flow = Flow {
            replaced: HashSet::new(),
            replacements: HashMap::new(),
            deferred: Vec::new(),
            callbacks,
            functions,
            slots: slots.clone(),
            result: Type::Dynamic,
            probe: Some(&probe),
        };
        let name = match &mut body[i].kind {
            S::Function(name, params, _, block) => {
                let mut dynamic = Vec::new();
                let mut defaults = vec![];
                for (index, p) in params.iter_mut().enumerate() {
                    if pass == Pass::Writes
                        && !p.rest
                        && let Some(expr) = &mut p.default
                    {
                        let effect = probe.default_effect(&flow, &dynamic, expr)?;
                        defaults.push((index, effect));
                    }
                    for (label, _) in p.bound_names() {
                        flow.declare(label, &p.ty, Unknown, true);
                        if pass == Pass::Writes && dynamic_param(p) {
                            if p.rest {
                                probe.rest.set(Some(index));
                            } else {
                                dynamic.push((index, flow.slots.len() - 1));
                            }
                            flow.slots.last_mut().unwrap().views[0].origin = Rc::new(Some(index));
                        }
                    }
                }
                let initial =
                    (dynamic.len() > 1 || probe.rest.get().is_some()).then(|| flow.clone());
                flow.block(block)?;
                let state = match probe.result.get() {
                    Some(_) if falls_through(block) => Maybe,
                    Some(state) => state,
                    None => Unknown,
                };
                if pass == Pass::Writes {
                    let writes = probe.write_effects(initial, &dynamic, block)?;
                    let sig = functions.get_mut(name).unwrap();
                    let mut updated = sig.defaults != defaults;
                    if updated {
                        Rc::make_mut(sig).defaults = defaults;
                    }
                    for (param, depth) in writes {
                        if sig.writes.get(&param).is_none_or(|old| depth < *old) {
                            Rc::make_mut(sig).writes.insert(param, depth);
                            updated = true;
                        }
                    }
                    changed |= updated;
                    updated.then(|| name.clone())
                } else {
                    let sig = functions.get_mut(name).unwrap();
                    if state > sig.result {
                        Rc::make_mut(sig).result = state;
                        Some(name.clone())
                    } else {
                        None
                    }
                }
            }
            S::Define(p, mutable, e) => {
                // A forward reference can prove an earlier fallback safe.
                // Only immutable aliases retain that proof across calls.
                let state = flow.expr(e)?;
                if (state.carries_null()
                    || matches!(state, TypedArray(_))
                    || (matches!(state, Present | PresentItems) && !*mutable))
                    && globals.get(&p.name).is_none_or(|g| state > g.state)
                {
                    globals.insert(
                        p.name.clone(),
                        Global {
                            ty: Type::Dynamic,
                            mutable: *mutable,
                            state,
                        },
                    );
                    slots = global_slots(globals);
                    Some(p.name.clone())
                } else {
                    None
                }
            }
            _ => unreachable!(),
        };
        if !registered[i] {
            for dep in probe.reads.into_inner() {
                users.entry(dep).or_default().push(i);
            }
            registered[i] = true;
        }
        if let Some(name) = name
            && let Some(indices) = users.get(&name)
        {
            for &j in indices {
                if !queued[j] {
                    queued[j] = true;
                    pending.push_back(j);
                }
            }
        }
    }
    Ok(changed)
}

fn check_body(
    body: &mut [Stmt],
    functions: &HashMap<String, Rc<Signature>>,
    globals: Vec<Slot>,
    callbacks: &HashSet<String>,
) -> Result<()> {
    let mut top = Flow {
        replaced: HashSet::new(),
        replacements: HashMap::new(),
        deferred: Vec::new(),
        callbacks,
        functions,
        slots: globals.clone(),
        probe: None,
        result: Type::Dynamic,
    };
    for stmt in body {
        if let S::Function(_, params, result, block) = &mut stmt.kind {
            let mut f = Flow {
                replaced: HashSet::new(),
                replacements: HashMap::new(),
                deferred: Vec::new(),
                callbacks,
                functions,
                slots: globals.clone(),
                probe: None,
                result: result.clone(),
            };
            for p in params {
                if let Some(default) = &mut p.default {
                    f.boundary(default, &p.ty)?;
                }
                for (name, _) in p.bound_names() {
                    f.declare(name, &p.ty, Unknown, true);
                }
            }
            f.block(block)?;
        } else {
            let mark = top.slots.len();
            top.stmt(stmt)?;
            for slot in &mut top.slots[mark..] {
                slot.global = true;
            }
        }
    }
    Ok(())
}

fn calls(e: &Expr) -> bool {
    match &e.kind {
        E::Call(..) | E::MethodCall { .. } => true,
        E::Literal(_) | E::Name(_) => false,
        E::Unary(_, a) | E::Property(a, _) => calls(a),
        E::Index(a, b) | E::Binary(_, a, b) | E::ShortCircuit(_, a, b) => calls(a) || calls(b),
        E::Choose(test, a, b) => calls(test) || calls(a) || calls(b),
        E::Arithmetic(_, args) => args.values.iter().any(calls),
        E::Spread(_, items) | E::Template(items) | E::Array(items) => items.iter().any(calls),
        E::Record(_, fields) => fields.iter().any(|f| calls(&f.value)),
    }
}

fn reject(e: &Expr) -> Error {
    let label = match &e.kind {
        E::Name(n) => format!("'{n}'"),
        _ => "value".to_owned(),
    };
    e.pos.error(format!(
        "nullable {label} requires a null check or ?? fallback"
    ))
}

impl Flow<'_> {
    fn declare(&mut self, name: &str, ty: &Type, state: State, mutable: bool) {
        self.slots.push(Slot {
            views: vec![View::fresh()],
            literal_len: None,
            name: name.into(),
            ty: Rc::new(ty.clone()),
            mutable,
            global: false,
            state: state.stored(ty, self.callbacks),
            nullable: state == Maybe || matches!(ty, Type::Nullable(_)),
        });
    }

    fn slot(&mut self, name: &str) -> Option<&mut Slot> {
        self.slots.iter_mut().rev().find(|s| &*s.name == name)
    }

    fn forget(&mut self, globals_only: bool) {
        for s in &mut self.slots {
            // Calls can resize through an alias, even for a const binding.
            s.literal_len = None;
            if (!globals_only || s.global) && s.mutable && s.nullable {
                s.state = Maybe;
            }
        }
    }

    fn assume(&mut self, e: &Expr, yes: bool) {
        match &e.kind {
            E::Unary("!", arg) => self.assume(arg, !yes),
            E::ShortCircuit(op, l, r) if (*op == "&&" && yes) || (*op == "||" && !yes) => {
                self.assume(l, yes);
                // A call on the right can rebind a live module variable
                // after the guard on the left. A later guard still counts.
                if calls(r) {
                    self.forget(true);
                }
                self.assume(r, yes);
            }
            E::Binary(op @ ("==" | "!="), l, r) => {
                if let (E::Name(name), E::Literal(Value::Null))
                | (E::Literal(Value::Null), E::Name(name)) = (&l.kind, &r.kind)
                    && let Some(s) = self.slot(name)
                    && s.nullable
                {
                    s.state = if (*op == "!=") == yes { Present } else { Maybe };
                }
            }
            _ => {}
        }
    }

    fn join(&mut self, a: &Self, b: &Self) {
        self.replaced = a.replaced.intersection(&b.replaced).copied().collect();
        self.replacements.clone_from(&a.replacements);
        for (&i, value) in &b.replacements {
            self.replacements.entry(i).or_default().include(value);
        }
        for ((slot, l), r) in self.slots.iter_mut().zip(&a.slots).zip(&b.slots) {
            slot.literal_len = l.literal_len.filter(|&n| r.literal_len == Some(n));
            slot.nullable = l.nullable || r.nullable;
            slot.state = merge(l.state, r.state);
            slot.views.clone_from(&l.views);
            for view in &r.views {
                view.include(&mut slot.views, 0);
            }
        }
    }

    fn rest_pack(&self, view: &View) -> bool {
        view.offset == 0
            && view.item.is_none()
            && view.origin.is_some()
            && self.probe.is_some_and(|p| p.rest.get() == *view.origin)
    }

    // A replacement carries the scalar captured at the store. Only
    // branches retaining the original slot depend on the caller's value.
    fn rest_scalar(&self, item: Option<usize>) -> bool {
        if self
            .replacements
            .iter()
            .any(|(&i, arg)| item.is_none_or(|n| n == i) && arg.depth == Some(0))
        {
            return true;
        }
        if item.is_some_and(|i| self.replaced.contains(&i)) {
            return false;
        }
        if let Some(probe) = self.probe
            && let Some(index) = probe.rest.get()
        {
            let key = (index, item);
            if let Some(source) = probe.rest_source.get() {
                return key == source;
            }
            probe.rest_reads.borrow_mut().insert(key);
        }
        false
    }

    fn select_rest(&self, v: &View, item: Option<usize>, offset: isize, out: &mut Vec<View>) {
        for (&i, value) in &self.replacements {
            if item.is_none_or(|n| n == i) {
                for path in &value.views {
                    path.include(out, offset);
                }
            }
        }
        if !item.is_some_and(|i| self.replaced.contains(&i)) {
            let mut selected = v.clone();
            selected.item = item;
            selected.offset = 1;
            selected.include(out, offset);
        }
    }

    // Spreading the whole pack selects the same children as rows[i].
    fn include_operand(&self, dst: &mut Argument, op: &Operand, item: Option<usize>) {
        let rest = self.probe.and_then(|p| p.rest.get());
        if rest.is_none() || op.width.is_some() {
            dst.include(&op.value);
            return;
        }
        dst.include_depth(op.value.depth);
        for v in &op.value.views {
            if *v.origin == rest && v.offset == 1 && v.item.is_none() {
                self.select_rest(v, item, 0, &mut dst.views);
                if self.rest_scalar(item) {
                    dst.depth = Some(0);
                }
            } else {
                v.include(&mut dst.views, 0);
            }
        }
    }

    fn views(&self, e: &Expr, offset: isize, out: &mut Vec<View>) {
        match &e.kind {
            E::Name(name) => {
                if let Some(s) = self.slots.iter().rev().find(|s| *s.name == **name) {
                    for v in &s.views {
                        v.include(out, offset);
                    }
                }
            }
            E::Index(base, index) => {
                let mut bases = vec![];
                self.views(base, 0, &mut bases);
                for v in bases {
                    if self.rest_pack(&v) {
                        self.select_rest(&v, rest_index(index), offset, out);
                    } else {
                        v.include(out, offset + 1);
                    }
                }
            }
            E::Array(items) => {
                for item in items {
                    self.views(item, offset - 1, out);
                }
            }
            E::Choose(_, a, b) => {
                self.views(a, offset, out);
                self.views(b, offset, out);
            }
            _ => {}
        }
    }

    fn binding_views(&self, e: &Expr) -> Vec<View> {
        let mut out = Vec::new();
        self.views(e, 0, &mut out);
        if out.is_empty() || matches!(e.kind, E::Array(_)) {
            out.push(View::fresh());
        }
        out
    }

    fn write_item(
        &mut self,
        target: &Expr,
        array: State,
        rhs: &Expr,
        value: State,
        item: Option<usize>,
    ) -> Result<()> {
        if matches!(array, TypedArray(_)) && value == Maybe && self.probe.is_none() {
            return Err(reject(rhs));
        }
        if let Some(probe) = self.probe {
            probe.may_write.set(true);
        }
        let mut bases = vec![];
        self.views(target, 0, &mut bases);
        if let Some(i) = item
            && bases.len() == 1
            && self.rest_pack(&bases[0])
        {
            // Snapshot the RHS before detaching, including rows[i] itself.
            let mut paths = vec![];
            self.views(rhs, 0, &mut paths);
            self.replaced.insert(i);
            self.replacements.insert(
                i,
                Argument {
                    depth: value.depth(),
                    views: paths,
                },
            );
            if matches!(value, NullableItems(_)) {
                self.apply_write(&bases, &[], value.depth());
            }
            return Ok(());
        }
        // Keep dynamic null placeholders consistent with literal construction.
        if matches!(rhs.kind, E::Literal(Value::Null)) {
            return Ok(());
        }
        // A call may change the read state without changing the element
        // contract of a typed array, including through a dynamic alias.
        if value == Maybe && self.probe.is_none() && matches!(array, NullableItems(_)) {
            for slot in &self.slots {
                let TypedArray(depth) = Unknown.stored(&slot.ty, self.callbacks) else {
                    continue;
                };
                if bases.iter().any(|base| {
                    base.offset >= 0
                        && slot.views.iter().any(|view| {
                            view.offset >= 0
                                && Rc::ptr_eq(&base.origin, &view.origin)
                                && (0..depth as isize).contains(&(base.offset - view.offset))
                        })
                }) {
                    return Err(reject(rhs));
                }
            }
        }
        let mut added = vec![];
        self.views(rhs, 0, &mut added);
        if value.depth().is_none() && added.is_empty() {
            return Ok(());
        }
        self.apply_write(&bases, &added, value.depth());
        Ok(())
    }

    fn apply_write(&mut self, bases: &[View], added: &[View], depth: Option<usize>) {
        if let (Some(probe), Some(n)) = (self.probe, depth) {
            for base in bases {
                if base.offset >= 0
                    && let Some(index) = *base.origin
                {
                    // The pack itself is private. Only writes below its
                    // first subscript reach the original argument.
                    let rest = probe.rest.get() == Some(index);
                    if rest && base.offset == 0 {
                        continue;
                    }
                    let distance = base.offset as usize + n + usize::from(!rest);
                    probe
                        .writes
                        .borrow_mut()
                        .entry((index, base.item))
                        .and_modify(|d| *d = (*d).min(distance))
                        .or_insert(distance);
                }
            }
        }
        for s in &mut self.slots {
            let mut shifts = vec![];
            for base in bases {
                shifts.extend(s.views.iter().filter_map(|v| base.distance(v)));
            }
            for shift in shifts {
                if let Some(n) = depth {
                    if let Some(probe) = self.probe {
                        probe.wrote_array.set(true);
                    }
                    s.state = merge(s.state, NullableItems(Reverse(n + shift)));
                }
                for view in added {
                    view.include(&mut s.views, -(shift as isize));
                }
            }
        }
    }

    fn need(&mut self, e: &mut Expr) -> Result<State> {
        let state = self.expr(e)?;
        if state == Maybe && self.probe.is_none() {
            return Err(reject(e));
        }
        Ok(state)
    }

    fn boundary(&mut self, e: &mut Expr, ty: &Type) -> Result<State> {
        let state = self.expr(e)?;
        if self.probe.is_some() {
            return Ok(state);
        }
        if state == Maybe && !matches!(ty, Type::Nullable(_) | Type::Dynamic) {
            return Err(reject(e));
        }
        wrap(e, ty, true);
        Ok(state)
    }

    fn expr(&mut self, e: &mut Expr) -> Result<State> {
        self.evaluate(e, false)
    }

    // Visit each operand exactly once, retaining the scalar state at the
    // time it is copied. Only a spread removes an array layer.
    fn pack_operand(&mut self, e: &mut Expr, spread: bool, out: &mut Vec<Operand>) -> Result<()> {
        if spread {
            match &mut e.kind {
                E::Array(items) => {
                    for item in items {
                        self.pack_operand(item, false, out)?;
                    }
                    return Ok(());
                }
                E::Spread(SpreadKind::Array(flags), items) => {
                    for (item, flag) in items.iter_mut().zip(flags) {
                        self.pack_operand(item, *flag, out)?;
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
        let state = self.expr(e)?;
        let (width, value) = if spread {
            let width = match &e.kind {
                E::Name(name) => self.slot(name).and_then(|slot| match &*slot.ty {
                    Type::Array(_, n) => Some(*n),
                    _ => slot.literal_len,
                }),
                _ => None,
            };
            (width, state.item())
        } else {
            (Some(1), state)
        };
        let mut views = self.binding_views(e);
        if spread {
            for v in &mut views {
                v.offset += 1;
            }
        }
        let depth = if !spread && matches!(e.kind, E::Literal(Value::Null)) {
            Some(0)
        } else {
            value.depth()
        };
        out.push(Operand {
            value: Argument { depth, views },
            width,
            nullable_at: (value == Maybe && self.probe.is_none()).then_some(e.pos),
        });
        Ok(())
    }

    // Only the outermost call of a defer runs later. Its arguments
    // execute immediately and capture the current storage identities.
    fn evaluate(&mut self, e: &mut Expr, delaying: bool) -> Result<State> {
        Ok(match &mut e.kind {
            E::Literal(Value::Null) => {
                if self.probe.is_some() {
                    Maybe
                } else {
                    Unknown
                }
            }
            E::Literal(_) => Present,
            E::Name(name) => {
                let checking = self.probe.is_none();
                if let Some(probe) = self.probe {
                    probe.reads.borrow_mut().insert(name.clone());
                }
                let Some(s) = self.slot(name) else {
                    return Ok(Unknown);
                };
                if checking && s.state == Present {
                    wrap(e, &s.ty, false);
                }
                s.state
            }
            E::Unary(_, arg) => {
                self.need(arg)?;
                Present
            }
            E::Binary("==" | "!=", l, r) => {
                self.expr(l)?;
                self.expr(r)?;
                Present
            }
            E::Binary(_, l, r) => {
                self.need(l)?;
                self.need(r)?;
                Present
            }
            E::Index(l, r) => {
                let array = self.need(l)?;
                self.need(r)?;
                if let Some(probe) = self.probe
                    && probe.rest.get().is_some()
                {
                    let mut views = vec![];
                    self.views(l, 0, &mut views);
                    if views.iter().any(|v| self.rest_pack(v)) && self.rest_scalar(rest_index(r)) {
                        return Ok(Maybe);
                    }
                }
                array.item()
            }
            E::ShortCircuit("??", l, r) => {
                let left = self.expr(l)?;
                let right = self.expr(r)?;
                if !matches!(left, Unknown | Maybe) {
                    left
                } else if left == Maybe && matches!(right, Unknown | Maybe) {
                    Maybe
                } else {
                    right
                }
            }
            E::ShortCircuit("?.", l, r) => {
                let state = self.expr(l)?;
                self.expr(r)?;
                if state == Maybe { Maybe } else { Unknown }
            }
            E::ShortCircuit(op, l, r) => {
                self.need(l)?;
                let mut rhs = self.clone();
                rhs.assume(l, *op == "&&");
                rhs.need(r)?;
                let before = self.clone();
                self.join(&before, &rhs);
                Present
            }
            E::Choose(test, l, r) => {
                self.need(test)?;
                let mut a = self.clone();
                let mut b = self.clone();
                a.assume(test, true);
                b.assume(test, false);
                let state = merge(a.expr(l)?, b.expr(r)?);
                self.join(&a, &b);
                state
            }
            E::Arithmetic(_, args) => {
                for arg in &mut args.values {
                    self.need(arg)?;
                }
                Present
            }
            E::Property(base, _) => {
                self.need(base)?;
                Unknown
            }
            E::MethodCall { method, args } => {
                let receiver = self.need(&mut args.values[0])?;
                if method == "push" && args.values.len() == 2 {
                    let value = self.expr(&mut args.values[1])?;
                    self.write_item(&args.values[0], receiver, &args.values[1], value, None)?;
                } else {
                    for arg in &mut args.values[1..] {
                        self.expr(arg)?;
                    }
                }
                self.forget(true);
                if method == "pop" && args.values.len() == 1 {
                    receiver.item()
                } else if receiver == NullableCallback && method == "call" {
                    Maybe
                } else {
                    Unknown
                }
            }
            E::Call(name, args) => {
                if let Some(probe) = self.probe {
                    probe.reads.borrow_mut().insert(name.clone());
                }
                let sig = self.functions.get(name);
                let positional = args.values.len() - args.named.len();
                let mut actuals = HashMap::new();
                let mut packed = vec![];
                let pack = sig
                    .is_some_and(|f| !args.spreads.is_empty() || (f.rest && args.named.is_empty()));
                for (i, arg) in args.values.iter_mut().enumerate() {
                    if pack {
                        self.pack_operand(arg, args.spreads.get(i) == Some(&true), &mut packed)?;
                        continue;
                    }
                    let state = self.expr(arg)?;
                    let Some(f) = sig else { continue };
                    let index = if i < positional {
                        i
                    } else {
                        let Some(index) = f
                            .args
                            .iter()
                            .position(|(n, _)| *n == args.named[i - positional].0)
                        else {
                            continue;
                        };
                        index
                    };
                    if state == Maybe
                        && self.probe.is_none()
                        && f.args
                            .get(index)
                            .is_some_and(|(_, ty)| !matches!(ty, Type::Nullable(_) | Type::Dynamic))
                    {
                        return Err(reject(arg));
                    }
                    if f.affects_arrays() {
                        let depth = if matches!(arg.kind, E::Literal(Value::Null)) {
                            Some(0)
                        } else {
                            state.depth()
                        };
                        // A temporary array still has an identity throughout
                        // the call, even if no caller binding names it.
                        let views = self.binding_views(arg);
                        actuals.insert((index, None), Argument { depth, views });
                    }
                }
                // Argument evaluation precedes the callee's first store.
                let guaranteed = if let Some(f) = sig.filter(|_| pack) {
                    Some(f.spread_arguments(&packed, &mut actuals, self)?)
                } else {
                    None
                };
                if let Some(f) = sig.filter(|f| f.affects_arrays()) {
                    if let Some(probe) = self.probe {
                        probe.may_write.set(true);
                    }
                    let writes = f.call_writes(actuals, guaranteed, &self.slots);
                    if delaying {
                        self.deferred.extend(writes);
                    } else if !writes.is_empty() {
                        self.apply_write(&writes, &[], Some(0));
                    }
                }
                self.forget(true);
                if crate::value::closure_interface(name).is_some_and(|n| self.callbacks.contains(n))
                {
                    NullableCallback
                } else {
                    sig.map_or(Unknown, |s| s.result)
                }
            }
            E::Array(items) => self.array_state(items, &[])?,
            E::Spread(SpreadKind::Array(flags), items) => self.array_state(items, flags)?,
            E::Spread(_, items) | E::Template(items) => {
                for item in items {
                    self.expr(item)?;
                }
                Present
            }
            E::Record(_, fields) => {
                for f in fields {
                    self.expr(&mut f.value)?;
                }
                Present
            }
        })
    }

    fn array_state(&mut self, items: &mut [Expr], flags: &[bool]) -> Result<State> {
        let mut state = PresentItems;
        for (i, item) in items.iter_mut().enumerate() {
            let mut value = self.expr(item)?;
            if flags.get(i) == Some(&true) {
                value = value.item();
            }
            // Literal null in storage remains a dynamic placeholder.
            match value {
                Maybe | NullableItems(_) if !matches!(item.kind, E::Literal(Value::Null)) => {
                    state = merge(state, NullableItems(Reverse(value.depth().unwrap() + 1)));
                }
                Unknown | Maybe if state == PresentItems => state = Unknown,
                _ => {}
            }
        }
        Ok(state)
    }

    fn finish_writes(&mut self, mark: usize) {
        if self.deferred.len() > mark {
            let writes = self.deferred.split_off(mark);
            self.apply_write(&writes, &[], Some(0));
        }
    }

    // A returned scalar is a snapshot, but an array remains shared
    // while cleanups run. Match only writes below the returned view.
    fn returned(&self, e: &Expr, mut state: State) -> State {
        if !self.deferred.is_empty() {
            let mut views = vec![];
            self.views(e, 0, &mut views);
            for base in &self.deferred {
                for view in &views {
                    if let Some(n) = base.distance(view) {
                        state = merge(state, NullableItems(Reverse(n)));
                    }
                }
            }
        }
        state
    }

    fn block(&mut self, stmts: &mut [Stmt]) -> Result<()> {
        let mark = self.slots.len();
        let saved = self.deferred.len();
        for stmt in stmts {
            self.stmt(stmt)?;
            if self.probe.is_some() && !falls_through(std::slice::from_ref(stmt)) {
                break;
            }
        }
        self.finish_writes(saved);
        self.slots.truncate(mark);
        Ok(())
    }

    fn stmt(&mut self, stmt: &mut Stmt) -> Result<()> {
        match &mut stmt.kind {
            S::Define(p, mutable, e) => {
                let state = self.boundary(e, &p.ty)?;
                let views = self.binding_views(e);
                self.declare(&p.name, &p.ty, state, *mutable);
                let slot = self.slots.last_mut().unwrap();
                slot.views = views;
                if let E::Array(items) = &e.kind {
                    slot.literal_len = Some(items.len());
                }
            }
            S::DefinePattern(pattern, mutable, e) => {
                self.need(e)?;
                for d in pattern.defaults_mut() {
                    self.expr(d)?;
                }
                for b in &pattern.bindings {
                    self.declare(&b.name, &Type::Dynamic, Unknown, *mutable);
                }
            }
            S::Assign(name, e) => {
                let ty = self
                    .slot(name)
                    .map(|s| (*s.ty).clone())
                    .unwrap_or(Type::Dynamic);
                let state = self.boundary(e, &ty)?;
                let stored = state.stored(&ty, self.callbacks);
                let views = self.binding_views(e);
                if let Some(s) = self.slot(name) {
                    s.views = views;
                    s.literal_len = match &e.kind {
                        E::Array(items) => Some(items.len()),
                        _ => None,
                    };
                    s.nullable |= state == Maybe;
                    s.state = if s.nullable && state == Unknown {
                        Maybe
                    } else {
                        stored
                    };
                }
            }
            S::AssignProperty { target, rhs, .. } => {
                self.need(target)?;
                self.expr(rhs)?;
            }
            S::AssignIndex {
                target,
                index,
                rhs,
                update,
            } => {
                let array = self.need(target)?;
                self.need(index)?;
                if let Some(op) = update
                    && op.op != "??"
                    && array.item() == Maybe
                    && self.probe.is_none()
                {
                    return Err(op
                        .index_pos
                        .error("nullable value requires a null check or ?? fallback"));
                }
                let value = self.expr(rhs)?;
                let item = if update.is_none() {
                    rest_index(index)
                } else {
                    None
                };
                self.write_item(target, array, rhs, value, item)?;
            }
            S::Block(body) => self.block(body)?,
            S::If(test, yes, no) => {
                self.need(test)?;
                let mut a = self.clone();
                let mut b = self.clone();
                a.assume(test, true);
                b.assume(test, false);
                a.block(yes)?;
                b.block(no)?;
                if !falls_through(yes) {
                    *self = b;
                } else if !falls_through(no) {
                    *self = a;
                } else {
                    self.join(&a, &b);
                }
            }
            S::Try(body, handler) => {
                let mut other = self.clone();
                other.forget(false);
                other.block(handler)?;
                self.block(body)?;
                let success = self.clone();
                self.join(&success, &other);
            }
            S::While(test, body) => {
                self.forget(false);
                self.need(test)?;
                self.assume(test, true);
                self.block(body)?;
                self.forget(false);
            }
            S::For {
                init,
                test,
                step,
                body,
            } => {
                let mark = self.slots.len();
                if let Some(i) = init {
                    self.stmt(i)?;
                }
                self.forget(false);
                self.need(test)?;
                self.assume(test, true);
                self.block(body)?;
                if let Some(s) = step {
                    self.stmt(s)?;
                }
                self.slots.truncate(mark);
                self.forget(false);
            }
            S::DoWhile(test, body) => {
                self.forget(false);
                self.block(body)?;
                self.need(test)?;
                self.forget(false);
            }
            S::ForIn {
                source, end, body, ..
            } => {
                self.need(source)?;
                if let Some(e) = end {
                    self.need(e)?;
                }
                self.forget(false);
                self.block(body)?;
                self.forget(false);
            }
            S::Switch(e, arms) => {
                self.expr(e)?;
                for arm in arms {
                    self.forget(false);
                    if let Some(test) = &mut arm.test {
                        self.expr(test)?;
                    }
                    self.block(&mut arm.body)?;
                }
                self.forget(false);
            }
            S::Return(e) => {
                let state = self.boundary(e, &self.result.clone())?;
                if let Some(probe) = self.probe {
                    let state = self.returned(e, state);
                    probe.result.set(Some(
                        probe.result.get().map_or(state, |prev| merge(prev, state)),
                    ));
                }
            }
            S::Print(args) => {
                for arg in args {
                    self.expr(arg)?;
                }
            }
            S::Defer { call, .. } => {
                self.evaluate(call, true)?;
            }
            S::Evaluate(e) | S::Throw(e) => {
                self.expr(e)?;
            }
            S::Function(..) | S::StructDecl(..) | S::Break | S::Continue => {}
        }
        Ok(())
    }
}
fn merge(a: State, b: State) -> State {
    if a == Maybe || b == Maybe {
        Maybe
    } else if let (NullableItems(l), NullableItems(r)) = (a, b) {
        NullableItems(l.max(r))
    } else if matches!(a, NullableItems(_)) {
        a
    } else if matches!(b, NullableItems(_)) {
        b
    } else if a == NullableCallback || b == NullableCallback {
        NullableCallback
    } else if a == b {
        a
    } else {
        Unknown
    }
}

//! Named calls reuse the positional call stack and the function's default
//! prologue. No sentinels: an explicit `null` is still a supplied value.
use super::{ArrayConstraintUndo, CallSite, Function, Pos, Result, Value};
use crate::syntax::bind_named;
use std::borrow::Cow;
use std::cell::OnceCell;

pub(super) struct NamedArgs {
    labels: Vec<(String, Pos)>,
    slots: OnceCell<(usize, Vec<usize>)>, // required prefix, source-to-parameter slots
}

impl NamedArgs {
    pub(super) fn new(labels: &[(String, Pos)]) -> Option<Box<Self>> {
        (!labels.is_empty()).then(|| {
            Box::new(Self {
                labels: labels.to_vec(),
                slots: OnceCell::new(),
            })
        })
    }

    pub(super) fn bind(&self, site: &CallSite, f: &Function, pos: Pos) -> Result<Cow<'_, [usize]>> {
        let required = f.params.len() - f.default_entries.len();
        if let Some((prefix, slots)) = self.slots.get() {
            // Never pin a dynamic callee or REPL binding. The positional
            // prefix is fixed by this site. Reuse a proven permutation only
            // if all labels still occupy those slots and coverage of required
            // parameters is unchanged. Casts/defaults use the current callee.
            let named = &slots[site.argc - self.labels.len()..];
            if site.target.is_some()
                || (*prefix == required
                    && self
                        .labels
                        .iter()
                        .zip(named)
                        .all(|((label, _), &i)| f.names.get(i) == Some(label)))
            {
                return Ok(Cow::Borrowed(slots));
            }
            return bind_named(&site.name, &f.names, required, site.argc, &self.labels, pos)
                .map(Cow::Owned);
        }
        let slots = bind_named(&site.name, &f.names, required, site.argc, &self.labels, pos)?;
        Ok(Cow::Borrowed(
            &self.slots.get_or_init(|| (required, slots)).1,
        ))
    }
}

#[derive(Default)]
pub(super) struct NamedStack {
    // Reused scratch space, empty between calls. Only sparse calls need to
    // keep values across execution of defaults, in reverse parameter order.
    ordered: Vec<Option<Value>>,
    pub(super) pending: Vec<(usize, usize, Value)>, // call depth, parameter slot, value
}

impl NamedStack {
    pub(super) fn arrange(
        &mut self,
        stack: &mut Vec<Value>,
        slots: &[usize],
        f: &Function,
        depth: usize,
        pos: Pos,
        undo: &mut ArrayConstraintUndo,
    ) -> Result<usize> {
        let base = stack.len() - slots.len();
        // All explicit expressions have run. Check them as a single boundary,
        // still in source order, before evaluating even the first default.
        Value::cast_many(
            &mut stack[base..],
            slots.iter().map(|&i| &f.params[i]),
            pos,
            undo,
        )?;
        if slots.iter().copied().eq(0..slots.len()) {
            return Ok(f.entry_at(slots.len()));
        }
        let width = slots.iter().max().unwrap() + 1;
        self.ordered.resize_with(width, || None);
        for (&i, value) in slots.iter().zip(stack.drain(base..)) {
            self.ordered[i] = Some(value);
        }
        let prefix = self.ordered.iter().take_while(|v| v.is_some()).count();
        for (i, value) in self.ordered.drain(prefix..).enumerate().rev() {
            if let Some(value) = value {
                self.pending.push((depth, prefix + i, value));
            }
        }
        stack.extend(self.ordered.drain(..).flatten());
        Ok(f.entry_at(prefix))
    }

    // Pattern reads insert extra locals after the required arguments. Park
    // any explicit optional suffix until the corresponding default guards.
    pub(super) fn defer_optional(
        &mut self,
        stack: &mut Vec<Value>,
        base: usize,
        required: usize,
        depth: usize,
    ) {
        while stack.len() > base + required {
            let value = stack.pop().unwrap();
            self.pending.push((depth, stack.len() - base, value));
        }
    }

    // Calls made inside defaults always enter a deeper frame. A tail call can
    // reuse this depth only after its own prologue has consumed every value.
    pub(super) fn take(&mut self, depth: usize, slot: usize) -> Option<Value> {
        let &(owner, index, _) = self.pending.last()?;
        (owner == depth && index == slot).then(|| self.pending.pop().unwrap().2)
    }
}

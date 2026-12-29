//! Named field admission and object identity; no interprocedural effects.
use super::*;
use crate::safety::functions::{Layout, Structs};
use std::rc::Rc;

pub(super) struct Layouts<'a> {
    ids: HashMap<&'a str, usize>,
    fields: Vec<&'a Layout>,
    reassigned: HashSet<usize>,
}

impl<'a> Layouts<'a> {
    pub(super) fn new(structs: &'a Structs, graph: &Graph<'_>) -> Self {
        let mut ids = HashMap::new();
        let mut fields = Vec::new();
        let mut nominal = HashMap::new();
        for (name, layout) in structs {
            // Multiple imports of one type cannot prove disjointness.
            let id = nominal.entry(Rc::as_ptr(layout)).or_insert_with(|| {
                fields.push(layout);
                fields.len() - 1
            });
            ids.insert(name.as_str(), *id);
        }
        let reassigned = (0..graph.slots.len())
            .filter(|&slot| graph.assigned(slot))
            .collect();
        Self {
            ids,
            fields,
            reassigned,
        }
    }

    fn named(&self, ty: &Type) -> Option<usize> {
        let Type::Named(n) = ty else { return None };
        self.ids.get(n.as_str()).copied()
    }

    pub(super) fn annotation(&self, ty: &Type, slot: usize) -> Record {
        Record {
            layout: self.named(ty),
            identity: (!self.reassigned.contains(&slot)).then_some((slot, false)),
        }
    }

    pub(super) fn has_field(&self, layout: Option<usize>, field: &str) -> bool {
        layout.is_some_and(|id| self.fields[id].contains(field))
    }
}

impl Plan<'_, '_> {
    pub(super) fn record_initializer(
        &self,
        pc: usize,
        slot: usize,
        p: &Param,
        init: &Expr,
    ) -> Record {
        let annotation = self.layouts.named(&p.ty);
        if annotation.is_none() && p.ty != Type::Dynamic {
            return Record::default();
        }
        // A call can reassign a mutable module binding even when there is no
        // explicit assignment to it in this CFG. Do not infer its layout or root.
        if self.layouts.reassigned.contains(&slot)
            || (slot < self.module_slots && self.bindings[&slot].mutable)
        {
            return Record {
                layout: annotation,
                identity: None,
            };
        }
        let initial = match &init.kind {
            E::Record(RecordKind::Named(n), _) => {
                self.layouts.ids.get(n.as_str()).map(|&layout| Record {
                    layout: Some(layout),
                    identity: Some((slot, true)),
                })
            }
            E::Name(n) => self.graph.slot(pc, n).and_then(|source| {
                // The annotation of a later (TDZ) declaration is not an origin.
                if earlier(self.graph.slots[source].1, p.pos) {
                    self.bindings.get(&source).map(|b| b.record)
                } else {
                    None
                }
            }),
            _ => None,
        };
        let initial = initial.unwrap_or_default();
        let layout = annotation.or(initial.layout);
        // A nominal cast either retains the receiver's identity or fails.
        let identity = Some(initial.identity.unwrap_or((slot, false)));
        Record { layout, identity }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Access {
    Read,
    Write { update: bool },
    Borrow { write: bool },
}

impl Visit<'_, '_, '_> {
    pub(super) fn has_field(&self) -> bool {
        self.active.iter().any(|l| l.field.is_some())
    }

    pub(super) fn exclusive_field(&self) -> bool {
        self.active.iter().any(|l| l.field.is_some() && l.write)
    }

    pub(super) fn property(
        &mut self,
        base: &Expr,
        field: &str,
        at: Pos,
        access: Access,
    ) -> Result<()> {
        let E::Name(n) = &base.kind else {
            if !matches!(access, Access::Read) || self.exclusive_field() {
                return Err(
                    at.error("cannot prove complex property access disjoint from a field borrow")
                );
            }
            return self.expr(base);
        };
        self.binding_access(n, base.pos, false)?;
        let slot = self.slot(n);
        let bindings = &self.plan.bindings;
        let binding = slot.and_then(|slot| bindings.get(&slot));
        let record = binding.map_or_else(Record::default, |b| b.record);
        let scalar_field = self.plan.layouts.has_field(record.layout, field);
        if !scalar_field && self.active.iter().any(|l| l.index.is_some() && l.write) {
            // Preserve the existing whole-aggregate rules for element loans.
            self.ordinary(n, base.pos, false)?;
        } else if matches!(access, Access::Read) && !scalar_field && self.exclusive_field() {
            // A dynamic property could return a container reaching the loan.
            self.scalars.push(at);
        }
        if binding.is_some_and(|b| matches!(b.storage, Storage::Scalar | Storage::Array)) {
            return Ok(());
        }
        for l in &self.active {
            if l.field.as_deref() != Some(field) {
                continue;
            }
            let op = match access {
                Access::Read if l.write => "field read",
                Access::Write { .. } if !self.plan.graph.last(self.pc, l.slot) => "field write",
                // An update reads the old field before the RHS; a simple
                // store may hand off after the RHS's last raw use.
                Access::Write { update: true } if l.write => "field read for update",
                Access::Borrow { write: true } => "write borrow",
                Access::Borrow { write: false } if l.write => "read borrow",
                _ => continue,
            };
            let old = bindings[&l.owner].record;
            if Some(l.owner) == slot {
                return Err(at.error(l.message(op)));
            }
            if let (Some((a, fresh_a)), Some((b, fresh_b))) = (old.identity, record.identity) {
                if a == b {
                    return Err(at.error(l.message(op)));
                }
                if fresh_a && fresh_b {
                    continue;
                }
            }
            if record.layout.is_some() && record.layout != old.layout {
                continue;
            }
            self.visible(l, at)?;
            self.remaining = self.remaining.checked_sub(128).ok_or_else(|| limit(at))?;
            self.guards.push((
                base.pos,
                Guard {
                    pos: at,
                    first: l.name.clone(),
                    kind: GuardKind::Field,
                    message: l.message(op),
                },
            ));
        }
        Ok(())
    }
}

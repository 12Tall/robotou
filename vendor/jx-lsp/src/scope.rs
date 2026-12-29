//! Shared lexical layout for VM stack slots and generated Rust bindings.
use crate::lexer::{Pos, Result};
use crate::syntax::Stmt;
use crate::value::Type;
use std::collections::HashMap;

#[derive(Clone)]
pub struct Local {
    pub index: usize,
    pub ty: Type,
    pub mutable: bool,
    pub initialized: bool,
}

pub fn uninitialized(name: &str, pos: Pos) -> crate::lexer::Error {
    pos.error(format!("cannot access '{name}' before initialization"))
}

#[derive(Default)]
pub struct Scope<'a> {
    parent: Option<&'a Scope<'a>>,
    // A declaration shadows outer bindings even before its initializer runs.
    names: HashMap<&'a str, Option<Local>>,
    pub slots: usize,
}

impl<'a> Scope<'a> {
    pub fn new(parent: Option<&'a Self>, body: &'a [Stmt]) -> Self {
        let mut scope = Self {
            parent,
            names: HashMap::new(),
            slots: parent.map_or(0, |s| s.slots),
        };
        for stmt in body {
            for name in stmt.kind.declared_names() {
                scope.names.insert(name, None);
            }
        }
        scope
    }

    // Reserve all parameter names up front: defaults cannot see body locals,
    // and a not-yet-initialized parameter still shadows outer bindings.
    pub fn with_params(params: impl Iterator<Item = (&'a str, Type)>, required: usize) -> Self {
        let mut scope = Self::default();
        for (name, ty) in params {
            let initialized = scope.slots < required;
            scope.bind(name, ty, true, initialized);
        }
        scope
    }

    // Pattern leaves do not have stack slots until unpacking succeeds.
    // Their names (and any deferred optionals) already shadow outer names.
    pub fn reserve_pattern_names(&mut self, params: &'a [crate::syntax::Param]) {
        for param in params {
            for (name, _) in param.bound_names() {
                self.names.entry(name).or_insert(None);
            }
        }
    }

    pub fn reserve_param(&mut self, name: &'a str, ty: Type) {
        self.bind(name, ty, true, false);
    }

    pub fn initialize_param(&mut self, name: &str) {
        self.names
            .get_mut(name)
            .unwrap()
            .as_mut()
            .unwrap()
            .initialized = true;
    }

    pub fn define(&mut self, name: &'a str, ty: Type, mutable: bool) -> usize {
        self.bind(name, ty, mutable, true)
    }

    fn bind(&mut self, name: &'a str, ty: Type, mutable: bool, initialized: bool) -> usize {
        let index = self.slots;
        self.slots += 1;
        self.names.insert(
            name,
            Some(Local {
                index,
                ty,
                mutable,
                initialized,
            }),
        );
        index
    }

    // Only the nearest declaration matters. Omitted parameters have
    // reserved slots and are checked separately by the default prologue.
    pub fn pending_local(&self, name: &str) -> bool {
        let mut scope = Some(self);
        while let Some(current) = scope {
            if let Some(entry) = current.names.get(name) {
                return entry.is_none();
            }
            scope = current.parent;
        }
        false
    }

    pub fn lookup(&self, name: &str, pos: Pos) -> Result<Option<Local>> {
        let local = self.resolve(name, pos)?;
        if local.as_ref().is_some_and(|v| !v.initialized) {
            return Err(uninitialized(name, pos));
        }
        Ok(local)
    }

    // AOT needs a parameter's type even when emitting a lazy TDZ failure.
    pub fn resolve(&self, name: &str, pos: Pos) -> Result<Option<Local>> {
        Ok(self.resolve_binding(name, pos)?.map(|(_, local)| local))
    }

    // Keep the declaration's spelling from the syntax tree so a backend
    // can distinguish two shadowing bindings even if they reuse a slot.
    pub fn resolve_binding(&self, name: &str, pos: Pos) -> Result<Option<(&'a str, Local)>> {
        let mut scope = Some(self);
        while let Some(current) = scope {
            if let Some((&declaration, entry)) = current.names.get_key_value(name) {
                return entry
                    .clone()
                    .map(|local| Some((declaration, local)))
                    .ok_or_else(|| uninitialized(name, pos));
            }
            scope = current.parent;
        }
        Ok(None)
    }
}

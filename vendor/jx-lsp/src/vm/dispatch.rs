//! A small cache per method instruction. Layout IDs describe immutable class
//! tables, not instance state. Always project the current receiver, even on a hit.
use super::{CallSite, MethodTarget, Methods, Pos, Result, StructId, Value};
use std::cell::RefCell;
use std::collections::HashMap;

pub(super) struct MethodSite {
    pub call: CallSite,
    pub json_target: Option<Box<crate::value::Type>>,
    pub parent: Option<StructId>,
    cache: RefCell<Cache>,
}

#[derive(Default)]
struct Cache {
    run: usize,
    routes: Vec<Route>,
    replace: usize,
}

struct Route {
    class: StructId,
    target: (usize, usize),
    fields: Vec<usize>,
}

impl MethodSite {
    pub fn new(call: CallSite, parent: Option<StructId>) -> Self {
        Self {
            call,
            json_target: None,
            parent,
            cache: RefCell::default(),
        }
    }

    // A failed REPL submission can leave an instance in an older global but
    // remove its methods and reuse a module or body slot. Cache only within
    // one execution, where no declarations can change underneath a call.
    pub fn lookup(
        &self,
        methods: &HashMap<StructId, Methods>,
        run: usize,
        receiver: &mut Value,
        pos: Pos,
    ) -> Result<Option<(usize, usize)>> {
        let Some(class) = self.parent.or_else(|| receiver.struct_id()) else {
            return Ok(None);
        };
        let mut cache = self.cache.borrow_mut();
        if cache.run != run {
            cache.routes.clear();
            cache.run = run;
            cache.replace = 0;
        }
        if let Some(route) = cache.routes.iter().find(|r| r.class == class) {
            for &slot in &route.fields {
                *receiver = receiver.field_at(slot);
            }
            return Ok(Some(route.target));
        }
        self.resolve(methods, class, receiver, pos, &mut cache)
    }

    fn resolve(
        &self,
        methods: &HashMap<StructId, Methods>,
        class: StructId,
        receiver: &mut Value,
        pos: Pos,
        cache: &mut Cache,
    ) -> Result<Option<(usize, usize)>> {
        const LIMIT: usize = 4;
        let Some(mut table) = methods.get(&class) else {
            return Ok(None);
        };
        let name = &self.call.name;
        let mut fields = Vec::new();
        let target = loop {
            match table.find(name, |id| methods.get(&id)) {
                Some((module, MethodTarget::Body(slot))) => break (module, slot),
                Some((_, MethodTarget::Component(slot))) => {
                    fields.push(slot);
                    *receiver = receiver.field_at(slot);
                    table = receiver
                        .struct_id()
                        .and_then(|id| methods.get(&id))
                        .expect("linked component class");
                }
                None => return Err(pos.error(format!("unknown method '{name}'"))),
            }
        };
        let route = Route {
            class,
            target,
            fields,
        };
        if cache.routes.len() < LIMIT {
            cache.routes.push(route);
        } else {
            cache.routes[cache.replace] = route;
            cache.replace = (cache.replace + 1) % LIMIT;
        }
        Ok(Some(target))
    }
}

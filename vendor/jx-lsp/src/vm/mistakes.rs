//! Names and argument counts that fail whenever their code runs. Running
//! stays lazy about both, so `jx check` only warns about them.
use super::{Builtin, CallSite, Code, Function, ModuleError, Namespace, Op, Pos, Prepared};
use super::{ReadSite, Result, Type, Vm, coroutines};

pub(crate) struct Mistake {
    pub error: ModuleError,
    /// The name that nothing declares, unless the arguments are wrong.
    pub name: Option<String>,
}

/// Sort by file and position, and drop repeated mistakes: inherited and
/// generic code is compiled more than once.
pub(crate) fn tidy(found: &mut Vec<Mistake>) {
    let key = |m: &Mistake| {
        let e = &m.error;
        (e.source.clone(), e.error.pos, e.error.message.clone())
    };
    found.sort_by_cached_key(key);
    found.dedup_by(|a, b| key(a) == key(b));
}

enum Callee<'a> {
    Function(&'a Function),
    Builtin(Builtin),
}

struct Finder<'a> {
    vm: &'a Vm,
    // Not in `vm.modules` yet: its index there will be `owner`.
    namespace: &'a Namespace,
    owner: usize,
    found: Vec<Mistake>,
}

impl Vm {
    /// The mistakes in a module that is prepared but not added yet.
    pub(super) fn mistakes(&self, module: &Prepared) -> Vec<Mistake> {
        let mut finder = Finder {
            vm: self,
            namespace: &module.namespace,
            owner: self.modules.len(),
            found: vec![],
        };
        finder.code(&module.init);
        for body in &module.namespace.bodies {
            finder.code(&body.code);
        }
        finder.found
    }
}

impl<'a> Finder<'a> {
    fn module(&self, id: usize) -> &'a Namespace {
        if id == self.owner {
            self.namespace
        } else {
            &self.vm.modules[id]
        }
    }

    fn code(&mut self, code: &Code) {
        let mut source = self.owner;
        for (pos, op) in code {
            let (result, name) = match op {
                Op::Source(id) => {
                    source = *id;
                    continue;
                }
                Op::Defer { action, .. } => {
                    self.code(action);
                    continue;
                }
                Op::Global(site) => (self.read(site, *pos), &site.name),
                Op::SetGlobal(name) => (self.global(name, *pos), name),
                Op::Call(site) => (self.call(site, *pos), &site.name),
                Op::Builtin(f, argc, named) => {
                    if let Err(error) = f.check(*argc, *named, *pos) {
                        self.add(source, error, None);
                    }
                    continue;
                }
                _ => continue,
            };
            if let Err(error) = result {
                let unknown = error.message.starts_with("unknown function '")
                    || error.message.starts_with("unknown variable '");
                self.add(source, error, unknown.then(|| name.clone()));
            }
        }
    }

    fn add(&mut self, source: usize, error: crate::lexer::Error, name: Option<String>) {
        self.found.push(Mistake {
            error: ModuleError::new(&self.module(source).source, error),
            name,
        });
    }

    fn read(&self, site: &ReadSite, pos: Pos) -> Result<()> {
        if site.name == "JSON" && !self.namespace.contains("JSON") {
            return Ok(());
        }
        self.global(&site.name, pos)
    }

    fn global(&self, name: &str, pos: Pos) -> Result<()> {
        let (module, original) = self.namespace.definition(self.owner, name);
        if self.module(module).global_slots.contains_key(original) {
            return Ok(());
        }
        Err(pos.error(format!("unknown variable '{name}'")))
    }

    fn call(&self, site: &CallSite, pos: Pos) -> Result<()> {
        let name = site.name.as_str();
        let callee = match site.target {
            Some((module, slot)) => Some(Callee::Function(&self.module(module).bodies[slot])),
            // Calls in `defer` are not linked.
            None => {
                let (module, original) = self.namespace.definition(self.owner, name);
                let module = self.module(module);
                let builtin = module.builtin(original).map(Callee::Builtin);
                let function = || module.functions.get(original).map(|&i| &module.bodies[i]);
                builtin.or_else(|| function().map(Callee::Function))
            }
        };
        match callee {
            Some(Callee::Builtin(f)) => f.check(site.argc, site.named.is_some(), pos).map(drop),
            Some(Callee::Function(f)) => f.accepts(site, pos),
            None if name == "#String" => site.conversion("String", pos),
            None if !self.namespace.contains(name) && name == "String" => {
                site.conversion(name, pos)
            }
            None if !self.namespace.contains(name) && Type::numeric_target(name).is_some() => {
                site.conversion(name.strip_prefix('#').unwrap_or(name), pos)
            }
            // Only --coroutines provides these, and the check cannot know.
            None if !self.namespace.contains(name) && coroutines::arity(name).is_some() => Ok(()),
            None => Err(pos.error(format!("unknown function '{name}'"))),
        }
    }
}

impl Function {
    fn accepts(&self, site: &CallSite, pos: Pos) -> Result<()> {
        if let Some(labels) = &site.named {
            return labels.bind(site, self, pos).map(drop);
        }
        if site.spread {
            return Ok(());
        }
        // A rest parameter takes every argument from its position on.
        let argc = if self.rest && site.argc + 1 >= self.params.len() {
            self.params.len()
        } else {
            site.argc
        };
        site.entry(self, argc, pos).map(drop)
    }
}

//! Nominal dispatch on the linked AST, before the VM assigns layout and body slots.
use crate::module::Module;
use crate::syntax::{RecordDecl, Statement};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(super) type Class = usize;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub module: usize,
    pub name: String,
    pub fields: Vec<String>,
}

#[derive(Default)]
pub(super) struct Routes {
    paths: HashMap<PathBuf, usize>,
    modules: Vec<Bindings>,
    classes: Vec<Methods>,
    pub(super) operators: HashSet<String>,
}

#[derive(Default)]
struct Bindings {
    names: HashMap<String, Class>,
    exports: HashSet<String>,
}

struct Methods {
    module: usize,
    parent: Option<Class>,
    slots: HashMap<String, Slot>,
}

enum Slot {
    Body(String),
    Forward { field: String, class: Option<Class> },
}

impl Routes {
    /// Index a module after inheritance linking, in dependency order.
    pub(super) fn add(&mut self, module: usize, m: &Module) {
        assert_eq!(module, self.modules.len(), "modules must be added in order");
        let mut bindings = Bindings::default();
        // Allocate all local identities first: parents and components can be
        // declared later in the same module.
        let first = self.classes.len();
        for stmt in &m.body {
            if let Statement::StructDecl(name, _, RecordDecl::Class) = &stmt.kind {
                bindings.names.insert(name.clone(), self.classes.len());
                self.classes.push(Methods {
                    module,
                    parent: None,
                    slots: HashMap::new(),
                });
                if m.exports.contains(name) {
                    bindings.exports.insert(name.clone());
                }
            }
        }
        for import in &m.imports {
            let Some(&source) = self.paths.get(&import.target) else {
                continue;
            };
            let source = &self.modules[source];
            for item in &import.names {
                if source.exports.contains(&item.exported) {
                    bindings
                        .names
                        .insert(item.name.clone(), source.names[&item.exported]);
                }
            }
        }
        for (alias, path, original) in &m.hidden {
            // Unlike public imports, inherited bindings can name private
            // classes, including in transitive dependencies.
            let class = if path == m.path.as_deref().unwrap_or(Path::new("")) {
                bindings.names.get(original).copied()
            } else {
                self.paths
                    .get(path)
                    .and_then(|&source| self.class(source, original))
            };
            if let Some(class) = class {
                bindings.names.insert(alias.clone(), class);
            }
        }
        for (name, &class) in &bindings.names {
            if class < first || name.starts_with('#') {
                continue;
            }
            let table = &mut self.classes[class];
            table.parent = m
                .parents
                .get(name)
                .and_then(|p| bindings.names.get(&p.name).copied());
            if let Some(forwards) = m.forwards.get(name) {
                // Use the declaring class's component constructor, not a
                // field annotation on a subclass or a user-visible alias.
                let components: HashMap<_, _> = m
                    .components
                    .get(name)
                    .into_iter()
                    .flat_map(|c| {
                        c.items
                            .iter()
                            .map(move |item| (item.field(c.layer), &item.name))
                    })
                    .collect();
                for (method, field) in forwards {
                    table.slots.insert(
                        method.clone(),
                        Slot::Forward {
                            field: field.clone(),
                            class: components
                                .get(field)
                                .and_then(|name| bindings.names.get(*name))
                                .copied(),
                        },
                    );
                }
            }
        }
        // Real bodies (including generated interface bridges) win over forwards,
        // just as in the VM. Do not look through a bridge's typed boundary.
        for stmt in &m.body {
            if let Statement::Function(name, ..) = &stmt.kind
                && let Some((owner, method)) =
                    name.strip_prefix('#').and_then(|n| n.split_once('.'))
                && let Some(&class) = bindings.names.get(owner)
                && class >= first
            {
                if method.starts_with("operator ") || method == "compareTo" {
                    self.operators.insert(method.into());
                }
                self.classes[class]
                    .slots
                    .insert(method.into(), Slot::Body(name.clone()));
            }
        }
        if let Some(path) = &m.path {
            self.paths.insert(path.clone(), module);
        }
        self.modules.push(bindings);
    }

    pub(super) fn class(&self, module: usize, name: &str) -> Option<Class> {
        self.modules.get(module)?.names.get(name).copied()
    }

    /// `receiver` is the concrete class, not a static base or interface type.
    /// `declaring` is the lexical owner of a `#super.` call.
    pub(super) fn resolve(
        &self,
        receiver: Class,
        method: &str,
        declaring: Option<Class>,
    ) -> Option<Target> {
        let parent = |class: Class| self.classes.get(class)?.parent;
        let (mut class, method) = if let Some(method) = method.strip_prefix("#super.") {
            let owner = declaring?;
            // A lexical super call still uses the original instance. Reject
            // unrelated receivers before projecting any of its private fields.
            if !std::iter::successors(Some(receiver), |&class| parent(class))
                .take(self.classes.len())
                .any(|class| class == owner)
            {
                return None;
            }
            (parent(owner)?, method)
        } else {
            (receiver, method)
        };
        let mut fields = Vec::new();
        // Every lookup step follows a parent or component edge. Linking rules
        // out cycles; the bound also makes an inconsistent index fail closed.
        for _ in 0..self.classes.len() {
            let table = self.classes.get(class)?;
            class = match table.slots.get(method) {
                Some(Slot::Body(name)) => {
                    return Some(Target {
                        module: table.module,
                        name: name.clone(),
                        fields,
                    });
                }
                Some(Slot::Forward { field, class }) => {
                    fields.push(field.clone());
                    (*class)?
                }
                None => table.parent?,
            };
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{inheritance, module::ModuleGraph, syntax};
    use std::fs;

    fn linked(graph: &mut ModuleGraph) -> Routes {
        inheritance::link_graph(graph).unwrap();
        let mut routes = Routes::default();
        for (i, module) in graph.modules.iter().enumerate() {
            routes.add(i, module);
        }
        routes
    }

    fn target(module: usize, name: &str, fields: &[&str]) -> Option<Target> {
        Some(Target {
            module,
            name: name.into(),
            fields: fields.iter().map(|s| (*s).into()).collect(),
        })
    }

    #[test]
    fn imports_hidden_bindings_and_lexical_super() {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!("jx-safety-routes-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let dir = Fixture(dir);
        fs::write(
            dir.0.join("engine.jx"),
            r#"
class Leaf(n:i32=1) { read():i32 => n }
export class Engine(...Leaf as leaf, key:Leaf=Leaf()) { who():i32 => 1 }
export interface Reader { read():i32 }
"#,
        )
        .unwrap();
        fs::write(
            dir.0.join("assembly.jx"),
            r#"
import {Engine as Motor, Reader as Readable} from './engine'
export class Base(...Motor as part):Readable
export class Holder : Motor
const view:Readable = Base()
const result = view.read()
"#,
        )
        .unwrap();
        let entry = dir.0.join("main.jx");
        fs::write(
            &entry,
            r#"
import {Base as Parent, Holder} from './assembly'
class Leaf
class Later : Holder
class Child : Parent { override who():i32 => super.who()+1 }
class Grand : Child {
    override who():i32 => super.who()+1
    override read():i32 => super.read()+1
}
"#,
        )
        .unwrap();
        let mut graph = ModuleGraph::from_file(&entry).unwrap();
        let routes = linked(&mut graph);
        assert_eq!(routes.class(1, "Motor"), routes.class(0, "Engine"));
        assert_eq!(routes.class(2, "Parent"), routes.class(1, "Base"));
        assert_eq!(routes.class(1, "Readable"), None);
        let leaf = routes.class(0, "Leaf").unwrap();
        assert_ne!(routes.class(2, "Leaf"), Some(leaf));
        let (hidden, _, _) = graph.modules[2]
            .hidden
            .iter()
            .find(|(_, _, original)| original == "Leaf")
            .unwrap();
        assert_eq!(routes.class(2, hidden), Some(leaf));

        let base = routes.class(1, "Base").unwrap();
        let child = routes.class(2, "Child").unwrap();
        let grand = routes.class(2, "Grand").unwrap();
        let later = routes.class(2, "Later").unwrap();
        let read = target(0, "#Leaf.read", &["#component:0:part", "#component:0:leaf"]);
        assert_eq!(routes.resolve(base, "read", None), read);
        assert_eq!(routes.resolve(child, "read", None), read);
        assert_eq!(
            routes.resolve(grand, "read", None),
            target(2, "#Grand.read", &[])
        );
        assert_eq!(routes.resolve(grand, "#super.read", Some(grand)), read);
        assert_eq!(
            routes.resolve(grand, "who", Some(child)),
            target(2, "#Grand.who", &[])
        );
        assert_eq!(
            routes.resolve(grand, "#super.who", Some(grand)),
            target(2, "#Child.who", &[])
        );
        assert_eq!(
            routes.resolve(grand, "#super.who", Some(child)),
            target(0, "#Engine.who", &["#component:0:part"])
        );
        assert_eq!(routes.resolve(grand, "#super.read", None), None);
        assert_eq!(routes.resolve(grand, "#super.read", Some(later)), None);
        assert_eq!(routes.resolve(grand, "missing", None), None);
        assert_eq!(routes.resolve(usize::MAX, "read", None), None);
    }

    #[test]
    fn preserves_bridge_bodies_and_declaring_component_layers() {
        let program = syntax::parse(
            r#"
class Local(...Lab as part):Base
class Base(...Item as part)
class Item { read(x) => x }
class Lab { other():i32 => 2 }
interface Reader { read(x:i32):i32 }
class View : Local, Reader
class Wrap(...Item as part):Reader
"#,
        )
        .unwrap();
        let mut graph =
            ModuleGraph::from_program(program, "routes", Path::new("."), None, |_| None).unwrap();
        let routes = linked(&mut graph);
        let view = routes.class(0, "View").unwrap();
        let wrap = routes.class(0, "Wrap").unwrap();
        assert_eq!(
            routes.resolve(view, "read", None),
            target(0, "#View.read", &[])
        );
        assert_eq!(
            routes.resolve(wrap, "read", None),
            target(0, "#Wrap.read", &[])
        );
        assert_eq!(
            routes.resolve(view, "#super.read", Some(view)),
            target(0, "#Item.read", &["#component:0:part"])
        );
        assert_eq!(
            routes.resolve(view, "other", None),
            target(0, "#Lab.other", &["#component:2:part"])
        );
        assert_eq!(routes.resolve(wrap, "#super.read", Some(wrap)), None);
    }
}

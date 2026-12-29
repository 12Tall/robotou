//! Resolve identifiers using open buffers and their known JX dependencies.
//! This makes navigation independent of the server's working directory.
mod signature;
mod unit;
use super::*;
use crate::lsp::{Server, field, text};
use crate::value::Value;
pub(crate) use signature::{Signature, signature};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use unit::{Role, Unit};

type Id = (usize, usize); // file, token
const INVALID: i32 = -32602;

struct Index {
    files: Vec<Unit>,
    links: HashMap<Id, Id>,
    aliases: HashSet<Id>,
}

impl Index {
    fn new(server: &Server) -> Self {
        Self::build(server, false)
    }

    fn build(server: &Server, references: bool) -> Self {
        let mut files = vec![];
        let mut paths = HashMap::new();
        let mut deps = BTreeSet::new();
        for (uri, doc) in &server.docs {
            if let Some(path) = &doc.path {
                paths.insert(path.clone(), files.len());
            }
            files.push(Unit::new(
                uri.to_string(),
                doc.path.clone(),
                doc.source.clone(),
            ));
            deps.extend(doc.imports.iter());
        }
        for path in deps {
            if paths.contains_key(path) || !is_source_path(path) {
                continue;
            }
            if let Ok(source) = crate::module::FileSource::open(path)
                && let Ok(uri) = url::Url::from_file_path(path)
            {
                paths.insert(path.clone(), files.len());
                files.push(Unit::new(
                    uri.into(),
                    Some(path.clone()),
                    Rc::from(source.contents()),
                ));
            }
        }
        if references && let Some(root) = server.root.as_deref() {
            for (path, source) in workspace::consumers(root, &paths) {
                let Ok(uri) = url::Url::from_file_path(&path) else {
                    continue;
                };
                paths.insert(path.clone(), files.len());
                files.push(Unit::new(uri.into(), Some(path), source));
            }
        }
        let mut links = HashMap::new();
        let mut aliases = HashSet::new();
        for (f, unit) in files.iter().enumerate() {
            for import in &unit.imports {
                if import.local != import.original {
                    aliases.insert((f, import.local));
                }
                let Some(base) = unit.path.as_deref().and_then(Path::parent) else {
                    continue;
                };
                if !import.path.starts_with("./") && !import.path.starts_with("../") {
                    continue;
                }
                let mut path = base.join(&import.path);
                if path.extension().is_none() {
                    path.set_extension("jx");
                }
                if let Some(path) = editor_path(&path)
                    && let Some(&other) = paths.get(&path)
                    && let Some(def) = files[other].exported(unit.at(import.original))
                {
                    for at in [import.local, import.original] {
                        links.insert((f, at), (other, def));
                    }
                }
            }
        }
        Self {
            files,
            links,
            aliases,
        }
    }

    // Follow an explicit alias for navigation, but keep its local spelling
    // independent when renaming either side of "import { a as b }".
    fn origin(&self, id: Id, rename: bool) -> Id {
        if rename && self.aliases.contains(&id) {
            return id;
        }
        self.links.get(&id).copied().unwrap_or(id)
    }

    fn resolve(&self, (f, i): Id, rename: bool, depth: usize) -> Option<Id> {
        let unit = &self.files[f];
        if depth > 24 || !unit.word(i) {
            return None;
        }
        let name = unit.at(i);
        if unit.roles.contains_key(&i) {
            return Some(self.origin((f, i), rename));
        }
        if matches!(unit.prev(i), "." | "?.") {
            let (file, owner) = self.shape((f, i.checked_sub(2)?), depth + 1)?;
            let &member = self.files[file].members.get(&owner)?.get(name)?;
            return Some((file, member));
        }
        // Do not confuse a key or a named argument with a local of the same name.
        if unit.at(i + 1) == ":" && matches!(unit.prev(i), "(" | "{" | ",") {
            let open = unit.sites[i].parent?;
            let (file, owner) = self.resolve((f, open.checked_sub(1)?), false, depth + 1)?;
            let def = &self.files[file];
            let at = def
                .parameter(owner, name)
                .or_else(|| def.members.get(&owner)?.get(name).copied())?;
            return Some((file, at));
        }
        let token = unit.lookup(i, name)?;
        Some(self.origin((f, token), rename))
    }

    // Infer only shapes supported by positive evidence. Follow annotated
    // parameters, constructors, record literals, aliases and typed results.
    // A collection has no declaration here: return its name where it is used
    // with type arguments, for `methods`.
    fn shape(&self, (f, i): Id, depth: usize) -> Option<Id> {
        if depth > 24 {
            return None;
        }
        let unit = &self.files[f];
        let i = match unit.at(i) {
            ")" => {
                let i = unit.sites[i].pair?.checked_sub(1)?;
                unit.generic_name(i).unwrap_or(i)
            }
            "}" => {
                let open = unit.sites[i].pair?;
                if unit.members.contains_key(&open) {
                    return Some((f, open));
                }
                open.checked_sub(1)?
            }
            _ => i,
        };
        let (file, decl) = self.resolve((f, i), false, depth + 1)?;
        let def = &self.files[file];
        if def.members.contains_key(&decl) {
            return Some((file, decl));
        }
        if unit.at(i + 1) == "<" && def.collection(decl).is_some() {
            return Some((f, i));
        }
        let next = if def.at(decl + 1) == "(" {
            def.sites[decl + 1].pair? + 1
        } else {
            decl + 1
        };
        if !matches!(def.at(next), ":" | "=") {
            return None;
        }
        let value = next + 1;
        if def.members.contains_key(&value) {
            return Some((file, value));
        }
        if matches!(def.at(value + 1), "." | "?.") && def.word(value + 2) {
            return self.shape((file, value + 2), depth + 1);
        }
        self.shape((file, value), depth + 1)
    }

    /// The methods of a collection that `shape` found.
    fn methods(&self, (file, i): Id) -> Option<Vec<String>> {
        let unit = &self.files[file];
        let (file, decl) = self.resolve((file, i), false, 0)?;
        let types: Vec<_> = (i + 2..unit.tokens.len())
            .take_while(|&k| unit.at(k) != ">")
            .filter(|&k| unit.word(k))
            .map(|k| unit.at(k))
            .collect();
        crate::stdlib::help::methods(self.files[file].collection(decl)?, &types)
    }

    fn location(&self, (file, i): Id) -> String {
        let unit = &self.files[file];
        format!(
            r#"{{"uri":{},"range":{}}}"#,
            quote(&unit.uri),
            unit.range(i)
        )
    }

    fn matches(&self, target: Id, rename: bool, include: bool) -> Vec<Id> {
        let mut names = HashSet::from([self.files[target.0].at(target.1)]);
        if !rename {
            for (&(file, i), &to) in &self.links {
                if to == target {
                    names.insert(self.files[file].at(i));
                }
            }
        }
        let mut found = vec![];
        for (f, unit) in self.files.iter().enumerate() {
            for i in 0..unit.tokens.len() {
                if !names.contains(unit.at(i)) || (!include && unit.roles.contains_key(&i)) {
                    continue;
                }
                if self.resolve((f, i), rename, 0) == Some(target) {
                    found.push((f, i));
                }
            }
        }
        found
    }

    fn can_rename(&self, id: Id) -> bool {
        let unit = &self.files[id.0];
        match unit.roles.get(&id.1) {
            Some(Role::Binding | Role::Param | Role::Function | Role::Type) => true,
            Some(Role::Import) => self.aliases.contains(&id),
            _ => false,
        }
    }

    fn rename(&self, target: Id, new: &str) -> Result<String, i32> {
        let valid = matches!(crate::lexer::lex(new).as_deref(),Ok([Token{kind:Kind::Word(s),..},_]) if s == new)
            && crate::syntax::parse(&format!("let {new} = null")).is_ok();
        if !valid || !self.can_rename(target) {
            return Err(INVALID);
        }
        let mut files = std::collections::BTreeMap::<usize, Vec<usize>>::new();
        for (file, i) in self.matches(target, true, true) {
            files.entry(file).or_default().push(i);
        }
        let mut changes = vec![];
        for (file, sites) in files {
            let unit = &self.files[file];
            let mut edits = vec![];
            let mut updated = unit.source.to_string();
            for &i in sites.iter().rev() {
                let old = unit.at(i);
                if new != old && unit.lookup(i, new).is_some() {
                    return Err(-32803);
                }
                let replacement = if unit.shorthand.contains(&i) {
                    format!("{old}: {new}")
                } else {
                    new.to_owned()
                };
                let start = unit.sites[i].byte;
                updated.replace_range(start..start + old.len(), &replacement);
                edits.push(format!(
                    r#"{{"range":{},"newText":{}}}"#,
                    unit.range(i),
                    quote(&replacement)
                ));
            }
            // A new name must not capture an existing reference. The parser
            // also rejects duplicate parameters and contextual keywords.
            if crate::syntax::parse(&updated).is_err() {
                return Err(-32803);
            }
            if new != unit.at(sites[0]) {
                for i in 0..unit.tokens.len() {
                    if unit.at(i) == new
                        && unit.prev(i) != "."
                        && !unit.roles.contains_key(&i)
                        && let Some(local) = unit.lookup(i, unit.at(sites[0]))
                        && self.origin((file, local), true) == target
                    {
                        return Err(-32803);
                    }
                }
            }
            changes.push(format!("{}:[{}]", quote(&unit.uri), edits.join(",")));
        }
        Ok(format!(r#"{{"changes":{{{}}}}}"#, changes.join(",")))
    }
}

pub(crate) fn members(server: &Server, uri: &str, receiver: usize) -> Members {
    let index = Index::new(server);
    let Some(file) = index.files.iter().position(|u| u.uri == uri) else {
        return vec![];
    };
    let Some((file, owner)) = index.shape((file, receiver), 0) else {
        return vec![];
    };
    let unit = &index.files[file];
    let Some(members) = unit.members.get(&owner) else {
        let methods = index.methods((file, owner)).unwrap_or_default();
        return methods
            .into_iter()
            .map(|m| (m[..m.find('(').unwrap_or(m.len())].into(), 2, m))
            .collect();
    };
    members
        .iter()
        .map(|(name, i)| {
            (
                name.clone(),
                if unit.roles.get(i) == Some(&Role::Method) {
                    2
                } else {
                    5
                },
                String::new(),
            )
        })
        .collect()
}

pub(crate) fn query(
    server: &Server,
    uri: &str,
    method: &str,
    params: &Value,
    line: usize,
    character: usize,
) -> Result<String, i32> {
    let index = Index::build(
        server,
        matches!(method, "textDocument/references" | "textDocument/rename"),
    );
    let file = index
        .files
        .iter()
        .position(|u| u.uri == uri)
        .ok_or(INVALID)?;
    let unit = &index.files[file];
    let pos = Cursor::new(&unit.source)
        .locate(line, character)
        .ok_or(INVALID)?;
    let rename = matches!(method, "textDocument/rename" | "textDocument/prepareRename");
    let site = unit
        .tokens
        .iter()
        .position(|t| matches!(t.kind, Kind::Word(_)) && t.pos <= pos && pos <= end(t));
    let Some((site, target)) = site
        .filter(|&i| !rename || unit.at(i) != "this")
        .and_then(|i| Some((i, index.resolve((file, i), rename, 0)?)))
    else {
        return match method {
            "textDocument/rename" => Err(INVALID),
            "textDocument/references" => Ok("[]".into()),
            _ => Ok("null".into()),
        };
    };
    match method {
        "textDocument/definition" => Ok(index.location(target)),
        "textDocument/hover" => {
            let unit_of = &index.files[target.0];
            let standard = unit_of.imported(target.1).and_then(|import| {
                let entry = crate::stdlib::help::find(&import.path, unit_of.at(import.original))?;
                Some(entry.hover(&import.path))
            });
            let value = quote(&standard.unwrap_or_else(|| unit_of.hover(target.1)));
            Ok(format!(
                r#"{{"contents":{{"kind":"plaintext","value":{value}}},"range":{}}}"#,
                unit.range(site)
            ))
        }
        "textDocument/references" => {
            let include = matches!(
                field(&field(params, "context"), "includeDeclaration"),
                Value::Bool(true)
            );
            let locations = index
                .matches(target, false, include)
                .into_iter()
                .map(|id| index.location(id))
                .collect::<Vec<_>>();
            Ok(format!("[{}]", locations.join(",")))
        }
        "textDocument/prepareRename" if index.can_rename(target) => Ok(unit.range(site)),
        "textDocument/prepareRename" => Ok("null".into()),
        "textDocument/rename" => index.rename(target, &text(params, "newName").ok_or(INVALID)?),
        _ => Err(-32601),
    }
}

/// Hover text for the last declaration of `name` in `source`, for the REPL:
/// a binding, function, type, method or import defined in this session.
pub(crate) fn describe(source: &str, name: &str) -> Option<String> {
    let unit = Unit::new(String::new(), None, Rc::from(source));
    let declared = |i: usize| {
        declaration(unit.prev(i)).is_some()
            || matches!(
                unit.roles.get(&i),
                Some(Role::Function | Role::Method | Role::Type)
            )
            || unit.imports.iter().any(|import| import.local == i)
    };
    let i = (0..unit.tokens.len())
        .rev()
        .find(|&i| unit.at(i) == name && declared(i))?;
    Some(unit.hover(i))
}

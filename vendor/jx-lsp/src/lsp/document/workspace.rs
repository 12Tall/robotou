//! Robotou extensions. Path completion reads one directory. Only explicit reference
//! searches and renames consider unopened consumers of a module.
use super::*;
use crate::lsp::{Document, Server};
use crate::module::FileSource;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::rc::Rc;

#[derive(Clone, Copy)]
pub(super) struct Context<'a> {
    server: &'a Server,
    file: &'a Path,
    root: &'a Path,
}

impl<'a> Context<'a> {
    pub fn new(server: &'a Server, document: &'a Document) -> Option<Self> {
        let file = document.path.as_deref()?;
        let root = server
            .root
            .as_deref()
            .filter(|root| file.starts_with(root))?;
        Some(Self { server, file, root })
    }

    pub fn source(self, module: &str) -> Option<Rc<str>> {
        if !module.starts_with("./") && !module.starts_with("../") {
            return None;
        }
        let mut path = self.file.parent()?.join(module);
        if path.extension().is_none() {
            path.set_extension("jx");
        }
        let path = editor_path(&path)?;
        if !path.starts_with(self.root) {
            return None;
        }
        if let Some(doc) = self
            .server
            .docs
            .values()
            .find(|d| d.path.as_ref() == Some(&path))
        {
            return Some(doc.source.clone());
        }
        let meta = path.metadata().ok()?;
        if !meta.is_file() || meta.len() > 1024 * 1024 {
            return None;
        }
        Some(Rc::from(FileSource::open(&path).ok()?.contents()))
    }

    pub fn paths(self, typed: &str) -> BTreeSet<String> {
        let mut paths = BTreeSet::new();
        if !typed.is_empty() && !typed.starts_with('.') {
            return paths;
        }
        let prefix = typed.rfind('/').map_or("./", |i| &typed[..=i]);
        let Some(dir) = self
            .file
            .parent()
            .and_then(|base| base.join(prefix).canonicalize().ok())
            .filter(|dir| dir.starts_with(self.root))
        else {
            return paths;
        };
        let mut add = |path: &Path, directory: bool| {
            if path == self.file || (!directory && !is_source_path(path)) {
                return;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && !name.starts_with('.')
                && !name.contains(['"', '\'', '\\', '\n', '\r'])
            {
                let suffix = if directory { "/" } else { "" };
                paths.insert(format!("{prefix}{name}{suffix}"));
            }
        };
        if let Ok(entries) = dir.read_dir() {
            for entry in entries.take(2048).flatten() {
                if let Ok(kind) = entry.file_type()
                    && (kind.is_dir() || kind.is_file())
                {
                    add(&entry.path(), kind.is_dir());
                }
            }
        }
        for doc in self.server.docs.values() {
            if let Some(path) = &doc.path
                && path.parent() == Some(&dir)
            {
                add(path, false);
            }
        }
        paths
    }
}

pub(super) fn exports(source: &str) -> Vec<(String, u8)> {
    let mut tokens = editor_tokens(source);
    tokens.retain(|t| !is_comment(t));
    tokens
        .windows(3)
        .filter_map(|t| {
            if spelling(&t[0]) != "export" {
                return None;
            }
            let (_, kind) = declaration(spelling(&t[1]))?;
            let Kind::Word(name) = &t[2].kind else {
                return None;
            };
            Some((name.clone(), kind))
        })
        .collect()
}

pub(super) fn consumers(root: &Path, known: &HashMap<PathBuf, usize>) -> Vec<(PathBuf, Rc<str>)> {
    let entries = ignore::WalkBuilder::new(root)
        .require_git(false)
        .parents(false)
        .max_depth(Some(24))
        .max_filesize(Some(1024 * 1024))
        .filter_entry(|entry| {
            !matches!(
                entry.file_name().to_str(),
                Some("target" | "node_modules" | "vendor")
            )
        })
        .build();
    let mut remaining = 8 * 1024 * 1024;
    let mut found = vec![];
    for entry in entries.take(20000).flatten() {
        if !entry.file_type().is_some_and(|kind| kind.is_file()) || !is_source_path(entry.path()) {
            continue;
        }
        let path = entry.into_path();
        if known.contains_key(&path) {
            continue;
        }
        let Ok(file) = FileSource::open(&path) else {
            continue;
        };
        let source = file.contents();
        if source.len() > remaining || found.len() >= 512 {
            break;
        }
        remaining -= source.len();
        if source.contains("import") {
            found.push((path, Rc::from(source)));
        }
    }
    found
}

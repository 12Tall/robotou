//! Source-level bindings. Keep the original spelling and coordinates; the
//! compiler's lowered AST has already expanded methods and some declarations.
use super::*;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Binding,
    Function,
    Type,
    Param,
    Field,
    Method,
    Import,
}

pub(super) struct Import {
    pub path: String,
    pub original: usize,
    pub local: usize,
}

pub(super) struct Site {
    pub byte: usize,
    line: usize,
    column: usize,
    pub parent: Option<usize>,
    pub pair: Option<usize>,
}

pub(super) struct Unit {
    pub uri: String,
    pub path: Option<PathBuf>,
    pub source: Rc<str>,
    pub tokens: Vec<Token>,
    pub sites: Vec<Site>,
    pub roles: HashMap<usize, Role>,
    pub imports: Vec<Import>,
    pub members: HashMap<usize, BTreeMap<String, usize>>,
    pub shorthand: HashSet<usize>,
    // None denotes file scope. Delimiters identify nested scopes.
    names: HashMap<Option<usize>, HashMap<String, usize>>,
    params: HashMap<usize, HashMap<String, usize>>,
    bodies: HashMap<usize, usize>,
    arrows: Vec<(usize, usize, usize)>,
}

impl Unit {
    pub fn new(uri: String, path: Option<PathBuf>, source: Rc<str>) -> Self {
        let mut tokens = editor_tokens(&source);
        tokens.retain(|t| !is_comment(t) && !matches!(t.kind, Kind::End));
        let mut sites: Vec<Site> = Vec::with_capacity(tokens.len());
        let mut stack = vec![];
        let mut cursor = Cursor::new(&source);
        for (i, token) in tokens.iter().enumerate() {
            cursor.advance(token.pos);
            let mark = spelling(token);
            let pair = if matches!(mark, ")" | "]" | "}") {
                stack.pop()
            } else {
                None
            };
            sites.push(Site {
                byte: cursor.byte,
                line: cursor.line,
                column: cursor.character,
                parent: stack.last().copied(),
                pair,
            });
            if let Some(open) = pair {
                sites[open].pair = Some(i);
            }
            // Each interpolation closes with its own brace, even inside a block.
            if matches!(mark, "(" | "[" | "{")
                || matches!(token.kind, Kind::Template { tail: false, .. })
            {
                stack.push(i);
            }
        }
        let mut unit = Self {
            uri,
            path,
            source,
            tokens,
            sites,
            roles: HashMap::new(),
            imports: vec![],
            members: HashMap::new(),
            shorthand: HashSet::new(),
            names: HashMap::new(),
            params: HashMap::new(),
            bodies: HashMap::new(),
            arrows: vec![],
        };
        unit.collect();
        unit
    }

    pub fn at(&self, i: usize) -> &str {
        self.tokens.get(i).map_or("", spelling)
    }

    pub fn prev(&self, i: usize) -> &str {
        i.checked_sub(1).map_or("", |n| self.at(n))
    }

    pub fn word(&self, i: usize) -> bool {
        self.tokens
            .get(i)
            .is_some_and(|t| matches!(t.kind, Kind::Word(_)))
    }

    pub fn range(&self, i: usize) -> String {
        let Site { line, column, .. } = self.sites[i];
        let end = column + self.at(i).encode_utf16().count();
        format!(
            r#"{{"start":{{"line":{line},"character":{column}}},"end":{{"line":{line},"character":{end}}}}}"#
        )
    }

    pub fn exported(&self, name: &str) -> Option<usize> {
        let &index = self.names.get(&None)?.get(name)?;
        (index >= 2 && self.at(index - 2) == "export").then_some(index)
    }

    pub fn lookup(&self, i: usize, name: &str) -> Option<usize> {
        let mut scope = self.sites[i].parent;
        for &(start, end, owner) in &self.arrows {
            if (start..end).contains(&i)
                && let Some(param) = self.parameter(owner, name)
            {
                return Some(param);
            }
        }
        loop {
            if let Some(&decl) = self.names.get(&scope).and_then(|n| n.get(name)) {
                return Some(decl);
            }
            let open = scope?;
            if let Some(&owner) = self.bodies.get(&open) {
                if let Some(param) = self.parameter(owner, name) {
                    return Some(param);
                }
                if name == "this" && self.roles.get(&owner) == Some(&Role::Type) {
                    return Some(owner);
                }
                if let Some(&field) = self.members.get(&owner).and_then(|m| m.get(name)) {
                    return Some(field);
                }
            }
            scope = self.sites[open].parent;
        }
    }

    pub fn parameter(&self, owner: usize, name: &str) -> Option<usize> {
        self.params.get(&owner)?.get(name).copied()
    }

    fn declare(&mut self, i: usize, scope: Option<usize>, role: Role) {
        let name = self.at(i).to_owned();
        self.names.entry(scope).or_default().insert(name, i);
        self.roles.insert(i, role);
    }

    fn member(&mut self, owner: usize, i: usize, role: Role) {
        let name = self.at(i).to_owned();
        self.members.entry(owner).or_default().insert(name, i);
        self.roles.insert(i, role);
    }

    // Skip nested calls, default values, object literals and array subscripts.
    fn direct_children(&self, open: usize) -> Vec<usize> {
        let mut i = open + 1;
        let mut result = vec![];
        let limit = self.sites[open].pair.unwrap_or(self.tokens.len());
        while i < limit {
            result.push(i);
            i = self.sites[i].pair.filter(|&end| end > i).unwrap_or(i) + 1;
        }
        result
    }

    fn import(&mut self, open: usize) {
        let Some(close) = self.sites[open].pair else {
            return;
        };
        let Some(Token {
            kind: Kind::Text(spec),
            ..
        }) = self.tokens.get(close + 2)
        else {
            return;
        };
        let path = spec.clone();
        for i in self.direct_children(open) {
            if !self.word(i) || !matches!(self.prev(i), "{" | ",") {
                continue;
            }
            let local = if self.at(i + 1) == "as" && self.word(i + 2) {
                i + 2
            } else {
                i
            };
            self.declare(local, None, Role::Import);
            self.roles.insert(i, Role::Import);
            self.imports.push(Import {
                path: path.clone(),
                original: i,
                local,
            });
        }
    }

    fn callable(&mut self, owner: usize, open: usize, class: bool) -> usize {
        let Some(close) = self.sites[open].pair else {
            return self.tokens.len();
        };
        self.bodies.insert(open, owner);
        for i in self.direct_children(open) {
            if self.word(i)
                && (matches!(self.prev(i), "(" | ",") || !class && self.prev(i) == "...")
            {
                if class {
                    self.member(owner, i, Role::Field);
                } else {
                    let name = self.at(i).to_owned();
                    self.params.entry(owner).or_default().insert(name, i);
                    self.roles.insert(i, Role::Param);
                }
            }
        }
        let mut body = close + 1;
        if self.at(body) == ":" {
            body += 2;
            while self.at(body) == "[" && self.at(body + 1) == "]" {
                body += 2;
            }
        }
        match self.at(body) {
            "{" => {
                self.bodies.insert(body, owner);
            }
            "=>" => {
                let mut stop = body + 1;
                while stop < self.tokens.len()
                    && self.tokens[stop].pos.line == self.tokens[body].pos.line
                    && !matches!(self.at(stop), ";" | "}")
                {
                    stop += 1;
                }
                self.arrows.push((body + 1, stop, owner));
            }
            _ => {}
        }
        body
    }

    fn collect(&mut self) {
        for i in 0..self.tokens.len() {
            let scope = self.sites[i].parent;
            if self.at(i) == "import" && self.at(i + 1) == "{" {
                self.import(i + 1);
            }
            if !self.word(i) || self.roles.contains_key(&i) {
                continue;
            }
            match self.prev(i) {
                "(" if i >= 3
                    && self.at(i - 2) == "catch"
                    && self.at(i - 3) == "}"
                    && self.at(i + 1) == ")"
                    && self.at(i + 2) == "{" =>
                {
                    self.declare(i, Some(i + 2), Role::Binding);
                }
                "for" if self.at(i + 1) == "in" => {
                    if let Some(body) = (i + 2..self.tokens.len()).find(|&j| {
                        self.sites[j].parent == scope && matches!(self.at(j), "{" | ";" | "}")
                    }) && self.at(body) == "{"
                    {
                        self.declare(i, Some(body), Role::Binding);
                    }
                }
                "let" | "const" => {
                    self.declare(i, scope, Role::Binding);
                    if self.at(i + 1) == "," && self.word(i + 2) && self.at(i + 3) == "=" {
                        self.declare(i + 2, scope, Role::Binding);
                    }
                }
                "fn" | "function" if self.at(i + 1) == "(" => {
                    self.declare(i, scope, Role::Function);
                    self.callable(i, i + 1, false);
                }
                "class" | "struct" | "interface" => {
                    self.declare(i, scope, Role::Type);
                    let body = if self.at(i + 1) == "(" {
                        self.callable(i, i + 1, true)
                    } else {
                        i + 1
                    };
                    if self.at(body) == "{" {
                        self.bodies.insert(body, i);
                        for k in self.direct_children(body) {
                            if !self.word(k) {
                                continue;
                            }
                            // Not a call in the expression of a short method.
                            let starts = matches!(self.prev(k), "{" | "}" | ";" | ",")
                                || self.tokens[k - 1].end_line < self.tokens[k].pos.line;
                            if self.at(k + 1) == "(" && starts {
                                self.member(i, k, Role::Method);
                                self.callable(k, k + 1, false);
                            } else if self.at(k + 1) == ":" && matches!(self.prev(k), "{" | ",") {
                                self.member(i, k, Role::Field);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        for i in 0..self.tokens.len() {
            if self.at(i) != "{" || !matches!(self.prev(i), "=" | "return" | ":" | "(" | "," | "=>")
            {
                continue;
            }
            for k in self.direct_children(i) {
                if self.word(k) && matches!(self.prev(k), "{" | ",") {
                    if self.at(k + 1) == ":" {
                        self.member(i, k, Role::Field);
                    } else if matches!(self.at(k + 1), "," | "}") {
                        self.shorthand.insert(k);
                        let name = self.at(k).to_owned();
                        self.members.entry(i).or_default().insert(name, k);
                    }
                }
            }
        }
    }

    /// The import that the token at `i` names.
    pub fn imported(&self, i: usize) -> Option<&Import> {
        self.imports
            .iter()
            .find(|item| item.local == i || item.original == i)
    }

    /// The original name of a collection imported at `i`.
    pub fn collection(&self, i: usize) -> Option<&str> {
        let import = self.imported(i)?;
        (import.path == "std.collections").then(|| self.at(import.original))
    }

    pub fn hover(&self, i: usize) -> String {
        if let Some(import) = self.imported(i) {
            let start = self.sites[import.original].byte;
            let end = self.sites[import.local].byte + self.at(import.local).len();
            return format!(
                "import {{ {} }} from {}",
                &self.source[start..end],
                quote(&import.path)
            );
        }
        let start = if declaration(self.prev(i)).is_some() {
            i - 1
        } else {
            i
        };
        let start = if self.prev(start) == "export" {
            start - 1
        } else {
            start
        };
        let byte = self.sites[start].byte;
        let line = self.source[byte..].lines().next().unwrap_or("");
        let signature = match self.roles.get(&i) {
            Some(Role::Function | Role::Method | Role::Type) => line
                .split(['{', ';'])
                .next()
                .unwrap_or("")
                .split("=>")
                .next()
                .unwrap_or(""),
            Some(Role::Param | Role::Field) => line.split([',', ')', '}']).next().unwrap_or(""),
            _ => line.split(';').next().unwrap_or(""),
        };
        let mut comments = vec![];
        let prefix = &self.source[..byte];
        if prefix.rsplit('\n').next().unwrap_or("").trim().is_empty() {
            for line in prefix
                .lines()
                .rev()
                .skip(usize::from(!prefix.ends_with('\n')))
            {
                let Some(text) = line.trim().strip_prefix("//") else {
                    break;
                };
                comments.push(text.trim_start_matches('/').trim());
            }
        }
        comments.reverse();
        let mut result = signature.trim().chars().take(512).collect::<String>();
        if !comments.is_empty() {
            result.push_str("\n\n");
            result.push_str(&comments.join("\n"));
        }
        result
    }
}

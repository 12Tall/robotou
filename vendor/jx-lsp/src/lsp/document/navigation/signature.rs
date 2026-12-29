//! Which call is open at a position, and which of its parameters comes next.
use super::*;
use crate::stdlib::help;
use std::ops::Range;

pub(crate) struct Signature {
    pub label: String,
    /// The byte range of each parameter in `label`.
    pub params: Vec<Range<usize>>,
    /// None after the last parameter, or when the argument is unclear.
    pub active: Option<usize>,
    /// A description, or empty.
    pub text: String,
    // Whether arguments can be given by name.
    named: bool,
}

impl Signature {
    fn standard(path: &str, name: &str) -> Option<Self> {
        let entry = help::find(path, name)?;
        let label = entry.usage(path);
        Some(Self {
            params: help::parameters(&label),
            label,
            active: None,
            text: entry.text.into(),
            named: entry.is_source(),
        })
    }

    fn method(label: String) -> Self {
        Self {
            params: help::parameters(&label),
            label,
            active: None,
            text: String::new(),
            named: true,
        }
    }

    /// The position of the parameter called `name`.
    fn position(&self, name: &str) -> Option<usize> {
        self.params.iter().position(|p| {
            let shown = &self.label[p.clone()];
            shown.split([':', '=']).next().unwrap_or("").trim() == name
        })
    }

    fn activate(&mut self, unit: &Unit, starts: &[usize], stop: usize) {
        let name =
            |i: usize| (i < stop && unit.word(i) && unit.at(i + 1) == ":").then(|| unit.at(i));
        let Some((&last, earlier)) = starts.split_last() else {
            return;
        };
        // The number of values in a spread array is not known here.
        if earlier.iter().any(|&i| unit.at(i) == "...") {
            return;
        }
        let used: Vec<_> = earlier.iter().filter_map(|&i| name(i)).collect();
        self.active = if let Some(name) = name(last) {
            self.position(name).filter(|_| self.named)
        } else {
            let given: Vec<_> = used.iter().filter_map(|n| self.position(n)).collect();
            (earlier.len() - used.len()..self.params.len()).find(|i| !given.contains(i))
        };
        if self.active.is_none()
            && used.is_empty()
            && name(last).is_none()
            && let Some(rest) = self.params.last()
            && self.label[rest.clone()].starts_with("...")
        {
            self.active = Some(self.params.len() - 1);
        }
    }

    /// The LSP result. `offsets` tells that the client takes parameter ranges.
    pub fn json(&self, offsets: bool) -> String {
        let utf16 = |byte: usize| self.label[..byte].encode_utf16().count();
        let params: Vec<_> = self
            .params
            .iter()
            // The protocol marks the first parameter when none is active.
            .filter(|_| self.active.is_some())
            .map(|p| {
                let label = if offsets {
                    format!("[{},{}]", utf16(p.start), utf16(p.end))
                } else {
                    quote(&self.label[p.clone()])
                };
                format!(r#"{{"label":{label}}}"#)
            })
            .collect();
        let text = match self.text.as_str() {
            "" => String::new(),
            text => format!(r#","documentation":{}"#, quote(text)),
        };
        format!(
            r#"{{"signatures":[{{"label":{}{text},"parameters":[{}]}}],"activeSignature":0,"activeParameter":{}}}"#,
            quote(&self.label),
            params.join(","),
            self.active.unwrap_or(0)
        )
    }
}

impl Unit {
    fn opens(&self, i: usize) -> bool {
        matches!(self.at(i), "(" | "[" | "{")
            || matches!(self.tokens[i].kind, Kind::Template { tail: false, .. })
    }

    /// Whether `<` after the name at `i` starts type arguments.
    fn generic(&self, i: usize) -> bool {
        self.word(i)
            && self
                .lookup(i, self.at(i))
                .is_some_and(|decl| self.at(decl + 1) == "<" || self.collection(decl).is_some())
    }

    /// The name before the type arguments that end at `close`.
    pub fn generic_name(&self, close: usize) -> Option<usize> {
        let open = (0..close)
            .rev()
            .take_while(|&i| self.word(i) || matches!(self.at(i), "," | "<"))
            .find(|&i| self.at(i) == "<")?;
        open.checked_sub(1).filter(|&name| self.generic(name))
    }

    /// The first token of each item between `open` and `stop`.
    fn items(&self, open: usize, stop: usize) -> Vec<usize> {
        let mut starts = vec![open + 1];
        let mut i = open + 1;
        while i < stop {
            if self.at(i) == "," {
                starts.push(i + 1);
            } else if self.at(i) == "<" && self.generic(i - 1) {
                i = (i..stop).find(|&k| self.at(k) == ">").unwrap_or(stop);
            } else if self.opens(i) {
                i = self.sites[i].pair.unwrap_or(stop);
            }
            i += 1;
        }
        starts
    }

    /// The source of tokens `first..stop` on one line, without the comments
    /// around them.
    fn text(&self, first: usize, stop: usize) -> String {
        if first >= stop {
            return String::new();
        }
        let start = self.sites[first].byte;
        let last = &self.tokens[stop - 1];
        let tail = &self.source[self.sites[stop - 1].byte..];
        let width = last.end_col.saturating_sub(last.pos.col);
        let length = match tail.char_indices().nth(width) {
            Some((i, _)) if last.pos.line == last.end_line => i,
            _ => tail.lines().next().unwrap_or("").len(),
        };
        let text = &self.source[start..self.sites[stop - 1].byte + length];
        if text.contains('\n') {
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        } else {
            text.into()
        }
    }

    /// How to call the function, class or method declared at `decl`.
    fn signature(&self, decl: usize) -> Option<Signature> {
        let role = self.roles.get(&decl)?;
        let mut open = decl + 1;
        match role {
            Role::Function | Role::Method | Role::Type => {
                if self.at(open) == "<" {
                    open = (open..self.tokens.len()).find(|&i| self.at(i) == ">")? + 1;
                }
            }
            Role::Binding if self.at(open) == "=" => open += 1,
            _ => return None,
        }
        let name = self.at(decl);
        // A lambda such as `x => x + 1`.
        if *role == Role::Binding && self.word(open) && self.at(open + 1) == "=>" {
            return Some(Signature::method(format!("{name}({})", self.at(open))));
        }
        let close = self
            .sites
            .get(open)?
            .pair
            .filter(|_| self.at(open) == "(")?;
        if *role == Role::Binding && !matches!(self.at(close + 1), "=>" | ":") {
            return None;
        }
        let mut label = format!("{name}(");
        let mut params = vec![];
        let starts = self.items(open, close);
        for (n, &first) in starts.iter().enumerate() {
            let stop = starts.get(n + 1).map_or(close, |next| next - 1);
            if first >= stop {
                continue;
            }
            if !params.is_empty() {
                label.push_str(", ");
            }
            let start = label.len();
            label.push_str(&self.text(first, stop));
            params.push(start..label.len());
        }
        label.push(')');
        if self.at(close + 1) == ":" && *role != Role::Type {
            let line = self.tokens[close].pos.line;
            let stop = (close + 2..self.tokens.len())
                .find(|&i| {
                    self.tokens[i].pos.line != line
                        || matches!(self.at(i), "{" | "=>" | ";" | "}" | ",")
                })
                .unwrap_or(self.tokens.len());
            label.push_str(": ");
            label.push_str(&self.text(close + 2, stop));
        }
        let text = self.hover(decl);
        Some(Signature {
            label,
            params,
            active: None,
            text: text.split_once("\n\n").map_or("", |t| t.1).into(),
            named: true,
        })
    }

    /// A function or class declared after an unfinished call, which seems to
    /// contain the rest of the file.
    fn later(&self, name: &str) -> Option<usize> {
        self.roles
            .iter()
            .filter(|&(&i, role)| {
                matches!(role, Role::Function | Role::Type)
                    && self.at(i) == name
                    && std::iter::successors(self.sites[i].parent, |&p| self.sites[p].parent)
                        .all(|open| self.sites[open].pair.is_none())
            })
            .map(|(&i, _)| i)
            .max()
    }
}

impl Index {
    fn callee(&self, id: Id) -> Option<Signature> {
        let (file, i) = id;
        let unit = &self.files[file];
        let name = unit.at(i);
        let member = matches!(unit.prev(i), "." | "?.");
        let target = self.resolve(id, false, 0).or_else(|| {
            let later = (!member).then(|| unit.later(name))??;
            Some((file, later))
        });
        if let Some((file, decl)) = target {
            let unit = &self.files[file];
            return match unit.imported(decl) {
                Some(import) => Signature::standard(&import.path, unit.at(import.original)),
                None => unit.signature(decl),
            };
        }
        let receiver = i.checked_sub(2).filter(|_| member)?;
        if unit.at(receiver) == "JSON" {
            return Signature::standard("std.json", name);
        }
        self.methods(self.shape((file, receiver), 0)?)?
            .into_iter()
            .find(|m| m.split('(').next() == Some(name))
            .map(Signature::method)
    }
}

/// The innermost call open at `pos`. Its array, object and template arguments
/// belong to it, but the block of a function argument does not.
pub(crate) fn signature(server: &Server, uri: &str, pos: Pos) -> Option<Signature> {
    let index = Index::new(server);
    let file = index.files.iter().position(|u| u.uri == uri)?;
    let unit = &index.files[file];
    let stop = unit.tokens.partition_point(|t| t.pos < pos);
    let last = stop.checked_sub(1)?;
    let mut open = if unit.opens(last) {
        last
    } else {
        unit.sites[last].parent?
    };
    let callee = loop {
        match unit.at(open) {
            "(" => {
                let before = open.checked_sub(1);
                match before.map_or("", |i| unit.at(i)) {
                    ")" | "]" => return None,
                    ">" => {
                        if let Some(name) = unit.generic_name(open - 1) {
                            break name;
                        }
                    }
                    _ => {
                        if let Some(i) = before.filter(|&i| unit.word(i)) {
                            break i;
                        }
                    }
                }
            }
            "{" if !matches!(
                unit.prev(open),
                "(" | "," | "[" | ":" | "=" | "?" | "??" | "..."
            ) =>
            {
                return None;
            }
            _ => {}
        }
        open = unit.sites[open].parent?;
    };
    // Its own parameter list, as in `fn f(`.
    if unit.roles.contains_key(&callee) {
        return None;
    }
    let mut found = index.callee((file, callee))?;
    found.activate(unit, &unit.items(open, stop), stop);
    Some(found)
}

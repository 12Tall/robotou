//! Likely corrections of a misspelled name, for the REPL and `jx check`.
//! Keep this out of diagnostic.rs, which is copied into generated programs.
use crate::diagnostic::quote;
use crate::lexer::Pos;
use crate::module::ModuleError;
use crate::stdlib::help;

const LIMIT: usize = 3;

/// What other languages call these functions, in lower case.
static ALIASES: &[(&str, &str)] = &[
    ("args", "arg"),
    ("argv", "arg"),
    ("average", "mean"),
    ("avg", "mean"),
    ("ceiling", "ceil"),
    ("charcodeat", "codeAt"),
    ("chr", "fromCode"),
    ("cwd", "currentDir"),
    ("dict", "Map"),
    ("exec", "runProcess"),
    ("exit", "setExitCode"),
    ("fromcharcode", "fromCode"),
    ("getcwd", "currentDir"),
    ("getpid", "processId"),
    ("listdir", "readDir"),
    ("lowercase", "toLower"),
    ("mkdir", "makeDir"),
    ("ord", "codeAt"),
    ("println", "print"),
    ("readfile", "readText"),
    ("regexp", "compile"),
    ("rmdir", "removeDir"),
    ("spawn", "runProcess"),
    ("tolowercase", "toLower"),
    ("touppercase", "toUpper"),
    ("uppercase", "toUpper"),
    ("writefile", "writeTextNew"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Suggestion {
    pub name: String,
    /// The standard module to import it from.
    pub from: Option<&'static str>,
    /// The name was right, and only the import is missing.
    pub exact: bool,
}

impl Suggestion {
    fn line(&self) -> String {
        match self.from {
            Some(path) if self.exact => format!(
                "  {0} is in {path}:  import {{ {0} }} from \"{path}\"",
                self.name
            ),
            Some(path) => format!(
                "  Did you mean {0}?  import {{ {0} }} from \"{path}\"",
                self.name
            ),
            None => format!("  Did you mean {}?", self.name),
        }
    }

    fn json(&self) -> String {
        let from = self.from.map_or("null".into(), quote);
        format!(r#"{{"name":{},"from":{from}}}"#, quote(&self.name))
    }
}

/// One line for each suggestion.
pub(crate) fn lines(found: &[Suggestion]) -> String {
    found.iter().map(|s| s.line() + "\n").collect()
}

pub(crate) fn json(found: &[Suggestion]) -> String {
    let items: Vec<_> = found.iter().map(Suggestion::json).collect();
    format!("[{}]", items.join(","))
}

/// Whether one letter is missing, extra or wrong in `typed`, or two
/// neighbours are swapped. Short names allow only a missing letter or a swap,
/// since most of them are one letter away from some other name.
fn near(typed: &str, name: &str) -> bool {
    let fold = |s: &str| s.chars().flat_map(char::to_lowercase).collect::<Vec<_>>();
    let (a, b) = (fold(typed), fold(name));
    if a.len() < 3 {
        return false;
    }
    let same = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let (x, y) = (&a[same..], &b[same..]);
    let missing = !y.is_empty() && *x == y[1..];
    let swapped = x.len() > 1 && y.len() > 1 && (x[0], x[1]) == (y[1], y[0]) && x[2..] == y[2..];
    let extra = !x.is_empty() && x[1..] == *y;
    let wrong = !x.is_empty() && !y.is_empty() && x[1..] == y[1..];
    missing || swapped || a.len() > 3 && (extra || wrong)
}

/// The best kind of match only, so that good guesses hide the weaker ones.
fn best(typed: &str, candidates: &[Suggestion]) -> Vec<Suggestion> {
    let lower = typed.to_lowercase();
    let alias = ALIASES.iter().find(|a| a.0 == lower).map(|a| a.1);
    let rules: [&dyn Fn(&str) -> bool; 4] = [
        &|name| name == typed,
        // `map` is more likely another language's function than the class Map.
        &|name| lower.chars().count() > 3 && name.to_lowercase() == lower,
        &|name| Some(name) == alias,
        &|name| near(typed, name),
    ];
    for rule in rules {
        let mut found: Vec<Suggestion> = vec![];
        for s in candidates.iter().filter(|s| rule(&s.name)) {
            // A name that is already there needs no import.
            if !found.iter().any(|f| f.name == s.name && f.from.is_none()) {
                found.push(Suggestion {
                    exact: s.name == typed,
                    ..s.clone()
                });
            }
        }
        if !found.is_empty() {
            found.truncate(LIMIT);
            return found;
        }
    }
    vec![]
}

fn local(names: impl IntoIterator<Item = String>) -> impl Iterator<Item = Suggestion> {
    let found = |name| Suggestion {
        name,
        from: None,
        exact: false,
    };
    names.into_iter().map(found)
}

fn library() -> impl Iterator<Item = Suggestion> {
    help::MODULES.iter().flat_map(|&(path, entries)| {
        entries.iter().map(move |entry| Suggestion {
            name: entry.name.into(),
            from: Some(path),
            exact: false,
        })
    })
}

/// Corrections of a function or variable, from the names in scope and the
/// library.
pub(crate) fn names(typed: &str, scope: Vec<String>) -> Vec<Suggestion> {
    let scope = scope.into_iter().filter(|name| name != typed);
    best(typed, &local(scope).chain(library()).collect::<Vec<_>>())
}

/// The byte offset of `name` in `source`, if that is what `pos` points at.
pub(crate) fn offset(source: &str, pos: Pos, name: &str) -> Option<usize> {
    let byte = crate::lsp::assist::byte(source, pos);
    let rest = source[byte..].strip_prefix(name)?;
    let identifier = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$');
    (!rest.starts_with(identifier)).then_some(byte)
}

/// Corrections of a module or export name in an import.
pub(crate) fn imports(error: &ModuleError) -> Vec<Suggestion> {
    let message = &error.error.message;
    let quoted = |text: &str| text.strip_suffix('\'').map(String::from);
    if let Some(path) = message.strip_prefix("unknown standard module '") {
        let modules = local(help::MODULES.iter().map(|m| m.0.into()));
        return quoted(path).map_or(vec![], |p| best(&p, &modules.collect::<Vec<_>>()));
    }
    let Some((path, name)) = message
        .strip_prefix("module '")
        .and_then(|rest| rest.rsplit_once("' does not export '"))
        .and_then(|(path, name)| Some((path, quoted(name)?)))
    else {
        return vec![];
    };
    let exports: Vec<_> = match help::module(path) {
        Some(entries) => entries.iter().map(|e| e.name.to_owned()).collect(),
        None => {
            let source = std::fs::read_to_string(path).unwrap_or_default();
            let program = crate::syntax::parse(&source);
            let mut names: Vec<_> = program.map_or(vec![], |p| p.exports.into_iter().collect());
            names.sort();
            names
        }
    };
    let here = best(&name, &local(exports).collect::<Vec<_>>());
    if !here.is_empty() {
        return here;
    }
    // Only an exact name says that the module is the mistake.
    best(&name, &library().collect::<Vec<_>>())
        .into_iter()
        .filter(|s| s.exact)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prepared_misspellings_find_their_names_and_other_names_find_nothing() {
        let list = include_str!("../tests/fixtures/misspellings.txt");
        let (mut wrong, mut count) = (vec![], [0, 0]);
        for line in list
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            let (typed, expected) = line.split_once(' ').unwrap();
            let found = names(typed, crate::lsp::assist::in_scope("", 0));
            assert!(found.len() <= LIMIT);
            count[usize::from(expected == "-")] += 1;
            let good = match expected {
                "-" => found.is_empty(),
                name => found.iter().any(|s| s.name == name && s.from.is_some()),
            };
            if !good {
                wrong.push((line, found));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert_eq!(count, [40, 20]);
    }

    #[test]
    fn aliases_name_real_functions() {
        assert!(ALIASES.is_sorted());
        for (alias, name) in ALIASES {
            assert!(
                *name == "print" || library().any(|s| s.name == *name),
                "{name}"
            );
            assert!(
                !library().any(|s| s.name.to_lowercase() == *alias),
                "{alias}"
            );
        }
    }

    #[test]
    fn exact_names_list_every_module_and_names_in_scope_come_first() {
        let from = |found: Vec<Suggestion>| found.iter().map(|s| s.from).collect::<Vec<_>>();
        assert_eq!(
            from(names("find", vec![])),
            [Some("std.regex"), Some("std.string")]
        );
        assert_eq!(
            lines(&names("sqrt", vec![])),
            "  sqrt is in std.math:  import { sqrt } from \"std.math\"\n"
        );
        assert_eq!(from(names("clmap", vec!["clamp".into()])), [None]);
        assert!(names("total", vec!["total".into()]).is_empty());
    }
}

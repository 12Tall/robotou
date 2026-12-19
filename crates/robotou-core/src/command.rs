//! Commands: named actions with a title, an optional slash name and a registry for lookup.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher};
use serde::{Deserialize, Serialize};

/// Identifier of a command, such as `tab.next` or `editor.save`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommandId(pub String);

impl CommandId {
    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for CommandId {
    fn from(s: &str) -> Self {
        CommandId(s.to_string())
    }
}

impl From<String> for CommandId {
    fn from(s: String) -> Self {
        CommandId(s)
    }
}

impl std::fmt::Display for CommandId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Description of one command as shown in menus and the palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Stable id.
    pub id: CommandId,
    /// Title shown to the user.
    pub title: String,
    /// Name used on the command line, without the slash (e.g. `split`).
    pub slash: Option<String>,
    /// Whether the command is listed on the hint line.
    pub hint: bool,
    /// On the command line, the rest of the line after the name is one argument, exactly as
    /// typed (quotes kept), instead of quoted words. For arguments that are code, such as SQL.
    pub raw: bool,
    /// The arguments it takes, as shown while typing it (e.g. `<path>` or `[name]`).
    pub args: Option<String>,
}

impl CommandSpec {
    /// A command with an id and a title and no slash name.
    pub fn new(id: &str, title: &str) -> Self {
        CommandSpec {
            id: CommandId::from(id),
            title: title.to_string(),
            slash: None,
            hint: false,
            raw: false,
            args: None,
        }
    }

    /// Sets the command-line name.
    pub fn slash(mut self, name: &str) -> Self {
        self.slash = Some(name.to_string());
        self
    }

    /// Takes the rest of the command line as typed: see [`CommandSpec::raw`].
    pub fn raw(mut self) -> Self {
        self.raw = true;
        self
    }

    /// Sets the arguments shown while the command is typed: see [`CommandSpec::args`].
    pub fn args(mut self, args: &str) -> Self {
        self.args = Some(args.to_string());
        self
    }

    /// Marks the command as shown on the hint line.
    pub fn hint(mut self) -> Self {
        self.hint = true;
        self
    }
}

/// What a command line names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved<'a> {
    /// A command, named by the first `words` words of the line.
    Found { spec: &'a CommandSpec, words: usize },
    /// No such command. When the first word is an action of panes other than the focused
    /// one, their full names, to suggest; otherwise empty.
    Unknown(Vec<String>),
}

/// Holds all known commands, in registration order.
#[derive(Debug, Default, Clone)]
pub struct CommandRegistry {
    specs: Vec<CommandSpec>,
}

impl CommandRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a command. A command with the same id is replaced in place. Returns true if it
    /// replaced an existing entry.
    pub fn register(&mut self, spec: CommandSpec) -> bool {
        match self.specs.iter_mut().find(|s| s.id == spec.id) {
            Some(existing) => {
                *existing = spec;
                true
            }
            None => {
                self.specs.push(spec);
                false
            }
        }
    }

    /// Removes the command `id`. Returns true if it was there.
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.specs.len();
        self.specs.retain(|s| s.id.as_str() != id);
        self.specs.len() != before
    }

    /// Looks up a command by id.
    pub fn get(&self, id: &str) -> Option<&CommandSpec> {
        self.specs.iter().find(|s| s.id.as_str() == id)
    }

    /// Looks up a command by its command-line name.
    pub fn find_slash(&self, name: &str) -> Option<&CommandSpec> {
        self.specs.iter().find(|s| s.slash.as_deref() == Some(name))
    }

    /// Prefer the longest explicit multi-word command, then a bare action of the focused
    /// pane, then a one-word command. A bare action of another pane is not guessed.
    pub fn resolve(&self, words: &[String], scope: Option<&str>) -> Resolved<'_> {
        let Some(first) = words.first() else {
            return Resolved::Unknown(Vec::new());
        };
        let found = |name: &str, words: usize| {
            self.find_slash(name)
                .map(|spec| Resolved::Found { spec, words })
        };
        if words.len() > 1 {
            // Bound the search by registered names, not the size of a pasted argument.
            let mut used = 1;
            let mut best = None;
            for spec in &self.specs {
                let Some(rest) = spec
                    .slash
                    .as_deref()
                    .and_then(|name| name.strip_prefix(first.as_str()))
                    .and_then(|rest| rest.strip_prefix(' '))
                else {
                    continue;
                };
                let mut args = words[1..].iter().map(String::as_str);
                if rest.split(' ').all(|part| args.next() == Some(part)) {
                    let count = words.len() - args.len();
                    if count > used {
                        used = count;
                        best = Some(spec);
                    }
                }
            }
            if let Some(spec) = best {
                return Resolved::Found { spec, words: used };
            }
        }
        if let Some(hit) = scope.and_then(|scope| found(&format!("{scope} {first}"), 1)) {
            return hit;
        }
        if let Some(hit) = found(first, 1) {
            return hit;
        }
        Resolved::Unknown(
            self.specs
                .iter()
                .filter_map(|s| s.slash.as_deref())
                .filter(|name| {
                    name.split_once(' ')
                        .is_some_and(|(_, action)| action == first)
                })
                .map(str::to_string)
                .collect(),
        )
    }

    /// Pairs of a one-word name and a pane command with that word as its action, where
    /// `scopes` are the panes' first words. Such a pair would make a bare word mean one thing
    /// with the pane focused and another elsewhere, so there should be none.
    pub fn clashes(&self, scopes: &[&str]) -> Vec<(String, String)> {
        let names: Vec<&str> = self
            .specs
            .iter()
            .filter_map(|s| s.slash.as_deref())
            .collect();
        let mut out = Vec::new();
        for one in names.iter().filter(|name| !name.contains(' ')) {
            for full in &names {
                if full
                    .split_once(' ')
                    .is_some_and(|(scope, action)| action == *one && scopes.contains(&scope))
                {
                    out.push((one.to_string(), full.to_string()));
                }
            }
        }
        out
    }

    /// All commands in registration order.
    pub fn list(&self) -> &[CommandSpec] {
        &self.specs
    }

    /// Commands matching the title in either language, slash name or id. An empty query
    /// returns every command in registration order.
    pub fn fuzzy(&self, query: &str) -> Vec<&CommandSpec> {
        let query = query.trim();
        if query.is_empty() {
            return self.specs.iter().collect();
        }
        let mut matcher = Matcher::new(Config::DEFAULT);
        let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
        let translations =
            (!query.is_ascii()).then(|| crate::i18n::catalog(crate::i18n::Lang::ZhCn));
        let mut buf = Vec::new();
        let mut scored: Vec<(u32, usize)> = self
            .specs
            .iter()
            .enumerate()
            .filter_map(|(i, spec)| {
                let mut text = format!(
                    "{} {} {}",
                    spec.title,
                    spec.slash.as_deref().unwrap_or(""),
                    spec.id
                );
                if let Some(title) = translations.and_then(|map| map.get(spec.title.as_str())) {
                    text.push(' ');
                    text.push_str(title);
                }
                let hay = nucleo_matcher::Utf32Str::new(&text, &mut buf);
                pattern.score(hay, &mut matcher).map(|s| (s, i))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, i)| &self.specs[i]).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> CommandRegistry {
        let mut r = CommandRegistry::new();
        r.register(CommandSpec::new("tab.next", "Next tab").hint());
        r.register(CommandSpec::new("editor.save", "Save file").slash("save"));
        r.register(CommandSpec::new("pane.split_right", "Split right").slash("vsplit"));
        r
    }

    #[test]
    fn register_get_and_replace() {
        let mut r = registry();
        assert_eq!(r.list().len(), 3);
        assert_eq!(r.get("editor.save").unwrap().title, "Save file");
        assert!(r.find_slash("vsplit").is_some());
        assert!(r.register(CommandSpec::new("editor.save", "Save")));
        assert!(r.remove("editor.save") && !r.remove("editor.save"));
        assert!(r.get("editor.save").is_none());
        r.register(CommandSpec::new("editor.save", "Save"));
        assert_eq!(
            r.list().len(),
            3,
            "re-registering replaces, does not duplicate"
        );
        assert_eq!(r.get("editor.save").unwrap().title, "Save");
        assert!(r.get("missing").is_none());
    }

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    fn resolved(r: &CommandRegistry, line: &str, scope: Option<&str>) -> Option<(String, usize)> {
        match r.resolve(&words(line), scope) {
            Resolved::Found { spec, words } => Some((spec.id.0.clone(), words)),
            _ => None,
        }
    }

    #[test]
    fn multi_word_commands_consume_only_the_longest_registered_name() {
        let mut r = CommandRegistry::new();
        for name in ["remote", "remote server install", "remote server"] {
            r.register(CommandSpec::new(name, name).slash(name));
        }
        assert_eq!(
            resolved(
                &r,
                "remote server install --lsp rust,python",
                Some("editor")
            ),
            Some(("remote server install".into(), 3))
        );
        assert_eq!(
            resolved(&r, "remote server", None),
            Some(("remote server".into(), 2))
        );
        assert_eq!(
            resolved(&r, "remote server other", None),
            Some(("remote server".into(), 2))
        );
        assert_eq!(
            resolved(&r, "remote servers", None),
            Some(("remote".into(), 1))
        );
    }

    #[test]
    fn names_resolve_with_the_focused_pane_first() {
        let mut r = CommandRegistry::new();
        for (id, name) in [
            ("subtab.close", "subtab close"),
            ("term.close", "term close"),
            ("sql.disconnect", "sql close"),
            ("term.run", "term run"),
            ("sql.execute", "sql run"),
            ("git.commit", "git commit"),
            ("panel.toggle_git", "git"),
            ("editor.open", "open"),
        ] {
            r.register(CommandSpec::new(id, id).slash(name));
        }
        let id = |line, scope| resolved(&r, line, scope);
        // The full name works from anywhere and uses two words.
        assert_eq!(
            id("sql close", Some("term")),
            Some(("sql.disconnect".into(), 2))
        );
        // A bare action is the focused pane's.
        assert_eq!(id("close", Some("sql")), Some(("sql.disconnect".into(), 1)));
        assert_eq!(id("run make", Some("term")), Some(("term.run".into(), 1)));
        // A one-word command works from anywhere.
        assert_eq!(
            id("open a.rs", Some("sql")),
            Some(("editor.open".into(), 1))
        );
        assert_eq!(id("git", None), Some(("panel.toggle_git".into(), 1)));
        // Another pane's action is not guessed, even when only one pane has it.
        assert_eq!(
            r.resolve(&words("commit -m x"), Some("editor")),
            Resolved::Unknown(vec!["git commit".into()])
        );
        assert_eq!(
            r.resolve(&words("run"), Some("editor")),
            Resolved::Unknown(vec!["term run".into(), "sql run".into()])
        );
        assert_eq!(r.resolve(&words("nope"), None), Resolved::Unknown(vec![]));
    }

    #[test]
    fn a_one_word_name_that_is_also_a_pane_action_is_a_clash() {
        let mut r = CommandRegistry::new();
        for (id, name) in [
            ("subtab.close", "close"),
            ("sql.disconnect", "sql close"),
            ("remote.close", "remote close"),
            ("editor.open", "open"),
        ] {
            r.register(CommandSpec::new(id, id).slash(name));
        }
        // `remote` is not a pane, so `remote close` is always typed in full.
        assert_eq!(
            r.clashes(&["sql", "editor"]),
            vec![("close".to_string(), "sql close".to_string())]
        );
    }

    #[test]
    fn fuzzy_ranks_matches_and_empty_query_lists_all() {
        let r = registry();
        assert_eq!(r.fuzzy("").len(), 3);
        let hits = r.fuzzy("split");
        assert_eq!(
            hits.first().map(|s| s.id.as_str()),
            Some("pane.split_right")
        );
        assert!(r.fuzzy("zzzqqq").is_empty());
    }
}

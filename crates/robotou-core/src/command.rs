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
    Found {
        spec: &'a CommandSpec,
        words: usize,
    },
    /// An action that several panes have and the focused one does not: their full names.
    Ambiguous(Vec<String>),
    Unknown,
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

    /// Looks up a command by id.
    pub fn get(&self, id: &str) -> Option<&CommandSpec> {
        self.specs.iter().find(|s| s.id.as_str() == id)
    }

    /// Looks up a command by its command-line name.
    pub fn find_slash(&self, name: &str) -> Option<&CommandSpec> {
        self.specs.iter().find(|s| s.slash.as_deref() == Some(name))
    }

    /// The command `words` name, with the focused pane's `scope` (such as `sql`) first. Names
    /// are `<scope> <action>` for a pane's commands and one word for the others. In order:
    /// the first two words as a full name; the first word as an action of the focused pane;
    /// the first word as a one-word name; the first word as the action of exactly one pane.
    pub fn resolve(&self, words: &[String], scope: Option<&str>) -> Resolved<'_> {
        let Some(first) = words.first() else {
            return Resolved::Unknown;
        };
        let found = |name: &str, words: usize| {
            self.find_slash(name)
                .map(|spec| Resolved::Found { spec, words })
        };
        if let Some(second) = words.get(1) {
            if let Some(hit) = found(&format!("{first} {second}"), 2) {
                return hit;
            }
        }
        if let Some(hit) = scope.and_then(|scope| found(&format!("{scope} {first}"), 1)) {
            return hit;
        }
        if let Some(hit) = found(first, 1) {
            return hit;
        }
        let mut owners: Vec<&CommandSpec> = self
            .specs
            .iter()
            .filter(|s| {
                s.slash
                    .as_deref()
                    .and_then(|name| name.split_once(' '))
                    .is_some_and(|(_, action)| action == first)
            })
            .collect();
        match owners.len() {
            0 => Resolved::Unknown,
            1 => Resolved::Found {
                spec: owners.remove(0),
                words: 1,
            },
            _ => Resolved::Ambiguous(owners.iter().filter_map(|s| s.slash.clone()).collect()),
        }
    }

    /// All commands in registration order.
    pub fn list(&self) -> &[CommandSpec] {
        &self.specs
    }

    /// Commands matching `query` (fuzzy, over title and id), best match first. An empty query
    /// returns every command in registration order.
    pub fn fuzzy(&self, query: &str) -> Vec<&CommandSpec> {
        let query = query.trim();
        if query.is_empty() {
            return self.specs.iter().collect();
        }
        let mut matcher = Matcher::new(Config::DEFAULT);
        let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
        let mut buf = Vec::new();
        let mut scored: Vec<(u32, usize)> = self
            .specs
            .iter()
            .enumerate()
            .filter_map(|(i, spec)| {
                let text = format!("{} {}", spec.title, spec.id);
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
    fn names_resolve_with_the_focused_pane_first() {
        let mut r = CommandRegistry::new();
        for (id, name) in [
            ("subtab.close", "close"),
            ("term.close", "term close"),
            ("sql.disconnect", "sql close"),
            ("term.run", "term run"),
            ("sql.execute", "sql run"),
            ("git.commit", "git commit"),
            ("panel.toggle_git", "git"),
        ] {
            r.register(CommandSpec::new(id, id).slash(name));
        }
        let id = |line, scope| resolved(&r, line, scope);
        // The full name works from anywhere and uses two words.
        assert_eq!(
            id("sql close", Some("term")),
            Some(("sql.disconnect".into(), 2))
        );
        // A bare action is the focused pane's, else the one-word command.
        assert_eq!(id("close", Some("sql")), Some(("sql.disconnect".into(), 1)));
        assert_eq!(
            id("close", Some("editor")),
            Some(("subtab.close".into(), 1))
        );
        assert_eq!(id("run make", Some("term")), Some(("term.run".into(), 1)));
        // An action only one pane has works anywhere.
        assert_eq!(
            id("commit -m x", Some("editor")),
            Some(("git.commit".into(), 1))
        );
        // A scope word alone is its own command when there is one.
        assert_eq!(id("git", None), Some(("panel.toggle_git".into(), 1)));
        // Several panes have `run`: the full names are offered.
        assert_eq!(
            r.resolve(&words("run"), Some("editor")),
            Resolved::Ambiguous(vec!["term run".into(), "sql run".into()])
        );
        assert_eq!(r.resolve(&words("nope"), None), Resolved::Unknown);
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

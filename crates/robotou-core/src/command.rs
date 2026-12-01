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

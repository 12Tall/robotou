//! The command drawer's categories. The drawer is the command line's list (Esc, or
//! Ctrl+Shift+A for every action): a column of categories on the left, the category's commands
//! on the right, and a line saying what the selected one does. A command belongs to the
//! category its id starts with.

/// What a click in the drawer lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// A category, by its index in [`names`].
    Category(usize),
    /// A command row, by its index in the list.
    Row(usize),
}

/// The categories after "All", each with the id prefixes (before the first `.`) it holds.
const GROUPS: &[(&str, &[&str])] = &[
    (
        "Editor",
        &["editor", "lsp", "problems", "goto", "nav", "files"],
    ),
    ("SQL", &["sql"]),
    ("Agent", &["agent"]),
    ("Terminal", &["term", "sessions"]),
    ("Git", &["git"]),
    ("Web", &["browser", "web"]),
    ("Debug", &["debug"]),
    ("Remote", &["remote", "ssh"]),
    (
        "Session",
        &[
            "session",
            "workspace",
            "app",
            "tab",
            "subtab",
            "pane",
            "focus",
            "panel",
            "menu",
            "palette",
            "context",
            "cmdline",
            "keys",
        ],
    ),
    ("Settings", &["settings", "otp", "mail"]),
];

/// The names shown in the category column: "All", the groups, then "Other".
pub fn names() -> Vec<&'static str> {
    std::iter::once("All")
        .chain(GROUPS.iter().map(|(name, _)| *name))
        .chain(std::iter::once("Other"))
        .collect()
}

/// The index in [`names`] of the category of command `id` (never 0, "All").
pub fn of(id: &str) -> usize {
    let prefix = id.split('.').next().unwrap_or(id);
    GROUPS
        .iter()
        .position(|(_, prefixes)| prefixes.contains(&prefix))
        .map_or(GROUPS.len() + 1, |i| i + 1)
}

/// Whether command `id` is shown in category `index` of [`names`].
pub fn shows(index: usize, id: &str) -> bool {
    index == 0 || of(id) == index
}

/// The category a pane's commands are in, so the drawer can open on it.
pub fn of_scope(scope: Option<&str>) -> usize {
    match scope {
        Some(scope) => match of(&format!("{scope}.x")) {
            i if i == GROUPS.len() + 1 => 0,
            i => i,
        },
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_fall_into_their_categories() {
        let names = names();
        assert_eq!(names[0], "All");
        assert_eq!(names[of("sql.connect")], "SQL");
        assert_eq!(names[of("agent.new")], "Agent");
        assert_eq!(names[of("editor.save")], "Editor");
        assert_eq!(names[of("session.save")], "Session");
        assert_eq!(names[of("tab.goto")], "Session");
        assert_eq!(names[of("otp.open")], "Settings");
        assert_eq!(names[of("whatever.x")], "Other");
        assert!(shows(0, "sql.connect") && shows(of("sql.x"), "sql.connect"));
        assert!(!shows(of("git.x"), "sql.connect"));
        assert_eq!(names[of_scope(Some("term"))], "Terminal");
        assert_eq!(of_scope(None), 0);
    }
}
